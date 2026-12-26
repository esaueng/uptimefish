//! The SQL implementation of [`Storage`], shared by both backends.
//!
//! This module is compiled twice, once inside [`crate::sqlite`] and once
//! inside [`crate::postgres`], each of which defines `Db` (the sqlx database
//! type), `BEGIN_WRITE` (the statement that starts a write transaction) and
//! the row-locking statements `LOCK_MONITOR`, `SHARE_MONITOR`,
//! `LOCK_MONITOR_LOCATION`, `LOCK_STATE` and `LOCK_PAGE`
//! before including it with `#[path]`. Every query is plain SQL both
//! databases accept, with `$1`-style parameters, so one copy of the code
//! serves both without generic sqlx bounds or macros, and the shared test
//! suite runs it against each.

mod accounts;
mod agents;
mod channels;
mod dashboard;
mod groups;
mod incidents;
mod maintenance;
mod monitors;
mod outbox;
mod pages;
mod replay;
mod results;
mod settings;
mod subscribers;

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use uptimefish_core::{
    CheckResult, Incident, LocationId, Monitor, MonitorId, MonitorState, Timestamp,
};

use self::results::Counts;
use super::{
    BEGIN_WRITE, DELETE_SOME_RESULTS, Db, LOCK_AGENT, LOCK_AGENT_RESULTS, LOCK_MAINTENANCE,
    LOCK_MONITOR, LOCK_MONITOR_LOCATION, LOCK_PAGE, LOCK_STATE, LOCK_SUBSCRIBER, LOCK_TO_DELETE,
    LOCK_TO_SHARE, LOCK_TO_UPDATE, LOCK_USERS, PRUNE_IN_SLICES, PRUNE_RESULTS, PRUNE_ROLLUPS,
    SHARE_MONITOR,
};
use crate::error::{ConflictKind, Result, StorageError};
use crate::id::{
    AccountId, AgentTokenId, ApiTokenId, ChannelId, IncidentId, MaintenanceId, MonitorGroupId,
    NoteId, OutboxId, SessionId, StatusPageId, SubscriberId, TagId, UserId,
};
use crate::outbox::{
    ClaimToken, NewOutbox, OutboxClaim, OutboxEntry, OutboxProgress, OutboxPruned, SenderId,
};
use crate::{
    Account, Agent, AgentLiveness, AgentMark, AgentToken, ApiToken, Bucket, Channel, ChannelInput,
    ClaimClock, DayUptime, Delivery, IncidentCounts, IncidentFilter, IncidentNote, IncidentRecord,
    MaintenanceFilter, MaintenanceInput, MaintenanceWindow, MonitorGroup, MonitorRecord,
    MonitorSummary, NewApiToken, NewDelivery, NewUser, Page, PageLayout, RollupBucket, SearchHit,
    SectionInput, Session, StatusPage, StatusPageInput, StatusPageMonitor, StatusPageSection,
    Storage, Subscriber, SubscriberTarget, Subscription, Tag, TimeRange, TokenHash, Uptime, User,
    UserUpdate,
};

type Pool = sqlx::Pool<Db>;
type Conn = <Db as sqlx::Database>::Connection;
type DbRow = <Db as sqlx::Database>::Row;

/// A storage backend: a connection pool with the schema migrated. Cheap to
/// clone; clones share the pool.
#[derive(Clone)]
pub struct Store {
    pool: Pool,
    revision: Option<i64>,
}

impl Store {
    pub(super) fn new(pool: Pool) -> Self {
        Self {
            pool,
            revision: None,
        }
    }

    // Use the same monitor lock as replay. In Postgres the next statement
    // gets a fresh snapshot after a competing replay commits. SQLite
    // serializes writers at BEGIN IMMEDIATE.
    async fn guard_state(&self, conn: &mut Conn, monitor: MonitorId) -> Result<()> {
        let Some(revision) = self.revision else {
            return Ok(());
        };
        lock_row(conn, LOCK_MONITOR, sql_id(monitor.get())).await?;
        let applied: Option<i64> =
            sqlx::query_scalar("SELECT target_id FROM spool_applied WHERE key=$1")
                .bind(format!("revision:{}", monitor.get()))
                .fetch_optional(conn)
                .await?;
        if applied.is_some_and(|at| at > revision) {
            return Err(StorageError::Conflict(crate::ConflictKind::Replayed));
        }
        Ok(())
    }

    /// Waits for connections in use to be returned, then closes them all.
    pub async fn close(&self) {
        self.pool.close().await;
    }

    async fn begin_write(&self) -> Result<sqlx::Transaction<'static, Db>> {
        Ok(self.pool.begin_with(BEGIN_WRITE).await?)
    }

    /// Before these monitors are deleted, deletes their results a few at a
    /// time where that keeps the database writable (see
    /// `DELETE_SOME_RESULTS`). `NotFound`, with nothing deleted, unless all
    /// of them are the account's. Cut short, it leaves a monitor with its
    /// newer results, to be deleted again. Returns whether it deleted any
    /// here, after which nothing may refuse to delete the monitors.
    async fn delete_results_first(
        &self,
        account: AccountId,
        monitors: &[MonitorId],
    ) -> Result<bool> {
        let Some(delete_some) = DELETE_SOME_RESULTS else {
            return Ok(false);
        };
        let ids = groups::distinct(monitors)?;
        if ids.is_empty() {
            return Ok(false);
        }
        {
            let mut conn = self.pool.acquire().await?;
            groups::ensure_monitors(&mut conn, account, &ids).await?;
        }
        for id in ids {
            results::delete_in_slices(&self.pool, delete_some, id).await?;
        }
        Ok(true)
    }
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store")
            .field("connections", &self.pool.size())
            .finish_non_exhaustive()
    }
}

/// An id as stored. Ids above `i64::MAX` are never assigned, and wrap to a
/// negative number that matches no row.
/// A batch's results by monitor id and then start time, so every batch
/// takes its row locks (monitor, then each hourly rollup, which follows
/// the start time) in one global order and no two can deadlock. Results
/// with the same monitor and start keep their batch order.
fn in_lock_order(batch: &[CheckResult]) -> Vec<&CheckResult> {
    let mut ordered: Vec<&CheckResult> = batch.iter().collect();
    ordered.sort_by_key(|result| (result.monitor, result.started_at));
    ordered
}

fn sql_id(id: u64) -> i64 {
    id as i64
}

/// An id read back. Assigned ids are always positive.
fn id_from(value: i64) -> u64 {
    value as u64
}

fn ms(t: Timestamp) -> i64 {
    t.as_unix_millis()
}

fn time(ms: i64) -> Timestamp {
    Timestamp::from_unix_millis(ms)
}

/// `NotFound` when a scoped update or delete touched nothing.
fn one(rows: u64) -> Result<()> {
    if rows == 0 {
        Err(StorageError::NotFound)
    } else {
        Ok(())
    }
}

fn count(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

/// Runs a backend's row-locking statement for the row with id `id`, which
/// holds until the transaction ends. `NotFound` if there is no such row.
async fn lock_row(conn: &mut Conn, statement: &'static str, id: i64) -> Result<()> {
    sqlx::query(statement)
        .bind(id)
        .fetch_optional(conn)
        .await?
        .map(|_| ())
        .ok_or(StorageError::NotFound)
}

/// `NotFound` unless the monitor exists in the account.
async fn ensure_monitor(conn: &mut Conn, account: AccountId, monitor: MonitorId) -> Result<()> {
    sqlx::query("SELECT 1 FROM monitors WHERE id = $1 AND account_id = $2")
        .bind(sql_id(monitor.get()))
        .bind(sql_id(account.get()))
        .fetch_optional(conn)
        .await?
        .map(|_| ())
        .ok_or(StorageError::NotFound)
}

impl Store {
    async fn append_batch(&self, batch: &[CheckResult], counts: Counts) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let mut tx = self.begin_write().await?;
        results::lock_agent_results(&mut tx, batch).await?;
        for result in in_lock_order(batch) {
            results::append(&mut tx, result, counts).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

#[async_trait]
impl Storage for Store {
    async fn spool_cluster_id(&self) -> Result<String> {
        replay::cluster(&mut *self.pool.acquire().await?).await
    }

    async fn replay_revision(&self) -> Result<i64> {
        Ok(
            sqlx::query_scalar("SELECT target_id FROM spool_applied WHERE key='monitor_revision'")
                .fetch_optional(&self.pool)
                .await?
                .unwrap_or(0),
        )
    }

    fn at_replay_revision(&self, revision: i64) -> Option<std::sync::Arc<dyn Storage>> {
        Some(std::sync::Arc::new(Self {
            pool: self.pool.clone(),
            revision: Some(revision),
        }))
    }

    async fn replay_target(&self) -> Result<String> {
        let mut conn = self.pool.acquire().await?;
        let writable: bool = sqlx::query_scalar(super::REPLAY_WRITABLE)
            .fetch_one(&mut *conn)
            .await?;
        if !writable {
            return Err(StorageError::Invalid("journal target is read-only"));
        }
        replay::cluster(&mut conn).await
    }

    async fn replay_results(
        &self,
        header: &uptimefish_spool::Header,
        batch: &[uptimefish_spool::ResultEntry],
        now: Timestamp,
    ) -> Result<u64> {
        replay::results(self, header, batch, now).await
    }

    async fn replay_transitions(
        &self,
        header: &uptimefish_spool::Header,
        records: &[uptimefish_spool::Record],
        now: Timestamp,
    ) -> Result<Vec<MonitorId>> {
        replay::transitions(self, header, records, now).await
    }

    async fn finish_replay(&self, header: &uptimefish_spool::Header, at: Timestamp) -> Result<()> {
        replay::finish(self, header, at).await
    }

    async fn replay_finished(&self, session: &uptimefish_spool::SessionId) -> Result<bool> {
        Ok(sqlx::query(
            "SELECT 1 FROM spool_applied WHERE key=$1 AND session=$2 AND kind='finished'",
        )
        .bind(format!("{session}:finished"))
        .bind(session.as_str())
        .fetch_optional(&self.pool)
        .await?
        .is_some())
    }

    async fn heartbeats_resume_at(&self) -> Result<Option<Timestamp>> {
        let at: Option<i64> = sqlx::query_scalar(
            "SELECT applied_at FROM spool_applied WHERE key = 'heartbeats_resume_at'",
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(at.map(time))
    }

    async fn create_account(&self, name: &str, now: Timestamp) -> Result<Account> {
        accounts::create_account(&self.pool, name, now).await
    }

    async fn account(&self, id: AccountId) -> Result<Account> {
        accounts::account(&self.pool, id).await
    }

    async fn delete_account(&self, id: AccountId) -> Result<()> {
        let mut tx = self.begin_write().await?;
        accounts::delete_account(&mut tx, id).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn ensure_default_account(&self, now: Timestamp) -> Result<Account> {
        let mut tx = self.begin_write().await?;
        let account = accounts::ensure_default_account(&mut tx, now).await?;
        tx.commit().await?;
        Ok(account)
    }

    async fn default_account(&self) -> Result<Option<Account>> {
        let mut conn = self.pool.acquire().await?;
        accounts::oldest_account(&mut conn).await
    }

    async fn count_users(&self) -> Result<u64> {
        accounts::count_users(&self.pool).await
    }

    async fn create_user(
        &self,
        account: AccountId,
        user: &NewUser,
        now: Timestamp,
    ) -> Result<User> {
        accounts::create_user(&self.pool, account, user, now).await
    }

    async fn create_first_user(
        &self,
        account: AccountId,
        user: &NewUser,
        now: Timestamp,
    ) -> Result<Option<User>> {
        let mut tx = self.begin_write().await?;
        sqlx::query(LOCK_USERS).execute(&mut *tx).await?;
        if accounts::count_users(&mut *tx).await? > 0 {
            return Ok(None);
        }
        let user = accounts::create_user(&mut *tx, account, user, now).await?;
        tx.commit().await?;
        Ok(Some(user))
    }

    async fn user(&self, account: AccountId, id: UserId) -> Result<User> {
        accounts::user(&self.pool, account, id).await
    }

    async fn user_by_email(&self, email: &str) -> Result<Option<User>> {
        accounts::user_by_email(&self.pool, email).await
    }

    async fn users(&self, account: AccountId) -> Result<Vec<User>> {
        accounts::users(&self.pool, account).await
    }

    async fn update_user(
        &self,
        account: AccountId,
        id: UserId,
        update: &UserUpdate,
        now: Timestamp,
    ) -> Result<User> {
        accounts::update_user(&self.pool, account, id, update, now).await
    }

    async fn delete_user(&self, account: AccountId, id: UserId) -> Result<()> {
        accounts::delete_user(&self.pool, account, id).await
    }

    async fn update_user_keeping_owner(
        &self,
        account: AccountId,
        id: UserId,
        update: &UserUpdate,
        now: Timestamp,
    ) -> Result<User> {
        let mut tx = self.begin_write().await?;
        sqlx::query(LOCK_USERS).execute(&mut *tx).await?;
        let before = accounts::count_owners(&mut *tx, account).await?;
        let user = accounts::update_user(&mut *tx, account, id, update, now).await?;
        keep_an_owner(&mut tx, account, before).await?;
        tx.commit().await?;
        Ok(user)
    }

    async fn delete_user_keeping_owner(&self, account: AccountId, id: UserId) -> Result<()> {
        let mut tx = self.begin_write().await?;
        sqlx::query(LOCK_USERS).execute(&mut *tx).await?;
        let before = accounts::count_owners(&mut *tx, account).await?;
        accounts::delete_user(&mut *tx, account, id).await?;
        keep_an_owner(&mut tx, account, before).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn create_session(
        &self,
        user: UserId,
        token: &TokenHash,
        now: Timestamp,
        expires_at: Timestamp,
    ) -> Result<Session> {
        accounts::create_session(&self.pool, user, token, now, expires_at).await
    }

    async fn session(&self, token: &TokenHash, now: Timestamp) -> Result<Option<(Session, User)>> {
        accounts::session(&self.pool, token, now).await
    }

    async fn touch_session(
        &self,
        id: SessionId,
        now: Timestamp,
        expires_at: Timestamp,
    ) -> Result<()> {
        accounts::touch_session(&self.pool, id, now, expires_at).await
    }

    async fn delete_session(&self, token: &TokenHash) -> Result<bool> {
        accounts::delete_session(&self.pool, token).await
    }

    async fn delete_user_sessions(&self, account: AccountId, user: UserId) -> Result<u64> {
        accounts::delete_user_sessions(&self.pool, account, user).await
    }

    async fn prune_sessions(&self, now: Timestamp) -> Result<u64> {
        accounts::prune_sessions(&self.pool, now).await
    }

    async fn create_api_token(
        &self,
        account: AccountId,
        token: &NewApiToken,
        now: Timestamp,
    ) -> Result<ApiToken> {
        accounts::create_api_token(&self.pool, account, token, now).await
    }

    async fn api_tokens(&self, account: AccountId) -> Result<Vec<ApiToken>> {
        accounts::api_tokens(&self.pool, account).await
    }

    async fn api_token_by_hash(
        &self,
        token: &TokenHash,
        now: Timestamp,
    ) -> Result<Option<(ApiToken, User)>> {
        accounts::api_token_by_hash(&self.pool, token, now).await
    }

    async fn touch_api_token(&self, id: ApiTokenId, now: Timestamp) -> Result<()> {
        accounts::touch_api_token(&self.pool, id, now).await
    }

    async fn delete_api_token(&self, account: AccountId, id: ApiTokenId) -> Result<()> {
        accounts::delete_api_token(&self.pool, account, id).await
    }

    async fn create_monitor(
        &self,
        account: AccountId,
        monitor: &Monitor,
        ping_token: Option<&TokenHash>,
        now: Timestamp,
    ) -> Result<MonitorRecord> {
        monitors::create(&self.pool, account, monitor, ping_token, None, now).await
    }

    async fn monitor(&self, account: AccountId, id: MonitorId) -> Result<MonitorRecord> {
        monitors::get(&self.pool, account, id).await
    }

    async fn monitors(&self, account: AccountId) -> Result<Vec<MonitorRecord>> {
        monitors::list(&self.pool, account).await
    }

    async fn count_monitors(&self, account: AccountId) -> Result<u32> {
        monitors::count(&self.pool, account).await
    }

    async fn update_monitor(
        &self,
        account: AccountId,
        monitor: &Monitor,
        now: Timestamp,
    ) -> Result<MonitorRecord> {
        let mut tx = self.begin_write().await?;
        let record = monitors::update(&mut tx, account, monitor, now).await?;
        tx.commit().await?;
        Ok(record)
    }

    async fn delete_monitor(&self, account: AccountId, id: MonitorId) -> Result<()> {
        self.delete_results_first(account, &[id]).await?;
        monitors::delete(&self.pool, account, id).await
    }

    async fn set_ping_token(
        &self,
        account: AccountId,
        id: MonitorId,
        token: Option<&TokenHash>,
        now: Timestamp,
    ) -> Result<()> {
        monitors::set_ping_token(&self.pool, account, id, token, now).await
    }

    async fn monitor_by_ping_token(&self, token: &TokenHash) -> Result<Option<MonitorRecord>> {
        monitors::by_ping_token(&self.pool, token).await
    }

    async fn record_ping(&self, id: MonitorId, at: Timestamp) -> Result<()> {
        monitors::record_ping(&self.pool, id, at).await
    }

    async fn active_monitors(&self) -> Result<Vec<MonitorRecord>> {
        monitors::active(&self.pool).await
    }

    async fn active_monitor(&self, id: MonitorId) -> Result<Option<MonitorRecord>> {
        monitors::active_one(&self.pool, id).await
    }

    async fn active_monitors_with_states(
        &self,
    ) -> Result<Vec<(MonitorRecord, Option<MonitorState>)>> {
        monitors::active_with_states(&self.pool).await
    }

    async fn create_monitor_at(
        &self,
        account: AccountId,
        monitor: &Monitor,
        ping_token: Option<&TokenHash>,
        location: Option<LocationId>,
        now: Timestamp,
    ) -> Result<MonitorRecord> {
        monitors::create(&self.pool, account, monitor, ping_token, location, now).await
    }

    async fn set_monitor_location(
        &self,
        account: AccountId,
        id: MonitorId,
        location: Option<LocationId>,
        now: Timestamp,
    ) -> Result<MonitorRecord> {
        monitors::set_location(&self.pool, account, id, location, now).await
    }

    async fn create_agent(&self, account: AccountId, name: &str, now: Timestamp) -> Result<Agent> {
        agents::create(&self.pool, account, name, now).await
    }

    async fn agent(&self, account: AccountId, id: LocationId) -> Result<Agent> {
        agents::get(&self.pool, account, id).await
    }

    async fn agents(&self, account: AccountId) -> Result<Vec<Agent>> {
        agents::list(&self.pool, account).await
    }

    async fn count_agents(&self, account: AccountId) -> Result<u32> {
        agents::count_for(&self.pool, account).await
    }

    async fn delete_agent(&self, account: AccountId, id: LocationId) -> Result<()> {
        let mut tx = self.begin_write().await?;
        agents::delete(&mut tx, account, id).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn create_agent_token(
        &self,
        account: AccountId,
        agent: LocationId,
        token: &TokenHash,
        now: Timestamp,
    ) -> Result<AgentToken> {
        let mut tx = self.begin_write().await?;
        let created = agents::create_token(&mut tx, account, agent, token, now).await?;
        tx.commit().await?;
        Ok(created)
    }

    async fn agent_tokens(&self, account: AccountId, agent: LocationId) -> Result<Vec<AgentToken>> {
        let mut conn = self.pool.acquire().await?;
        agents::tokens(&mut conn, account, agent).await
    }

    async fn revoke_agent_token(
        &self,
        account: AccountId,
        agent: LocationId,
        id: AgentTokenId,
        now: Timestamp,
    ) -> Result<()> {
        agents::revoke_token(&self.pool, account, agent, id, now).await
    }

    async fn agent_by_token(&self, token: &TokenHash) -> Result<Option<(AgentToken, Agent)>> {
        agents::by_token(&self.pool, token).await
    }

    async fn touch_agent(
        &self,
        agent: LocationId,
        token: AgentTokenId,
        now: Timestamp,
    ) -> Result<()> {
        let mut tx = self.begin_write().await?;
        agents::touch(&mut tx, agent, token, now).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn agent_monitors(
        &self,
        account: AccountId,
        agent: LocationId,
    ) -> Result<Vec<MonitorRecord>> {
        let mut conn = self.pool.acquire().await?;
        agents::monitors(&mut conn, account, agent).await
    }

    async fn agent_batch_seen(&self, agent: LocationId, batch_id: &str) -> Result<bool> {
        agents::batch_seen(&self.pool, agent, batch_id).await
    }

    async fn record_agent_batch(
        &self,
        agent: LocationId,
        batch_id: &str,
        now: Timestamp,
    ) -> Result<bool> {
        agents::record_batch(&self.pool, agent, batch_id, now).await
    }

    async fn prune_agent_batches(&self, before: Timestamp) -> Result<u64> {
        agents::prune_batches(&self.pool, before).await
    }

    async fn agent_liveness(&self) -> Result<Vec<AgentLiveness>> {
        agents::liveness(&self.pool).await
    }

    async fn set_agent_offline(&self, agent: LocationId, mark: AgentMark) -> Result<bool> {
        agents::set_offline(&self.pool, agent, mark).await
    }

    async fn append_results(&self, batch: &[CheckResult]) -> Result<()> {
        self.append_batch(batch, Counts::Fully).await
    }

    async fn append_maintenance_results(&self, batch: &[CheckResult]) -> Result<()> {
        self.append_batch(batch, Counts::Maintenance).await
    }

    async fn append_extra_results(&self, batch: &[CheckResult]) -> Result<()> {
        self.append_batch(batch, Counts::Extra).await
    }

    async fn newest_result_at(&self, monitor: MonitorId) -> Result<Option<Timestamp>> {
        results::newest(&self.pool, monitor).await
    }

    async fn results(
        &self,
        account: AccountId,
        monitor: MonitorId,
        range: TimeRange,
        page: Page,
    ) -> Result<Vec<CheckResult>> {
        let mut conn = self.pool.acquire().await?;
        ensure_monitor(&mut conn, account, monitor).await?;
        results::list(&mut conn, monitor, range.check()?, page).await
    }

    async fn failed_results(
        &self,
        account: AccountId,
        monitor: MonitorId,
        range: TimeRange,
        page: Page,
    ) -> Result<Vec<CheckResult>> {
        let mut conn = self.pool.acquire().await?;
        ensure_monitor(&mut conn, account, monitor).await?;
        results::failed(&mut conn, monitor, range.check()?, page).await
    }

    async fn uptime(
        &self,
        account: AccountId,
        monitor: MonitorId,
        range: TimeRange,
    ) -> Result<Uptime> {
        let mut conn = self.pool.acquire().await?;
        ensure_monitor(&mut conn, account, monitor).await?;
        results::uptime(&mut conn, monitor, range.check()?).await
    }

    async fn series(
        &self,
        account: AccountId,
        monitor: MonitorId,
        range: TimeRange,
        width: Duration,
    ) -> Result<Vec<Bucket>> {
        let mut conn = self.pool.acquire().await?;
        ensure_monitor(&mut conn, account, monitor).await?;
        results::series(&mut conn, monitor, range.check()?, width).await
    }

    async fn daily_uptime(
        &self,
        account: AccountId,
        monitor: MonitorId,
        days: u32,
        now: Timestamp,
    ) -> Result<Vec<DayUptime>> {
        let mut conn = self.pool.acquire().await?;
        ensure_monitor(&mut conn, account, monitor).await?;
        results::daily(&mut conn, monitor, days, now).await
    }

    async fn prune_results(&self, before: Timestamp) -> Result<u64> {
        results::prune_results(&self.pool, before).await
    }

    async fn prune_rollups(&self, before: Timestamp) -> Result<u64> {
        results::prune_rollups(&self.pool, before).await
    }

    async fn save_state(&self, monitor: MonitorId, state: &MonitorState) -> Result<()> {
        let mut tx = self.begin_write().await?;
        self.guard_state(&mut tx, monitor).await?;
        incidents::save_state(&mut tx, monitor, state).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn record_observation(&self, result: &CheckResult, state: &MonitorState) -> Result<()> {
        let mut tx = self.begin_write().await?;
        results::lock_agent_results(&mut tx, std::slice::from_ref(result)).await?;
        self.guard_state(&mut tx, result.monitor).await?;
        // The append's shared lock keeps the monitor until the commit. If it
        // is already gone, the append skips the result and saving the state
        // fails with `NotFound`, which rolls the transaction back.
        results::append(&mut tx, result, Counts::Fully).await?;
        incidents::save_state(&mut tx, result.monitor, state).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn states(&self) -> Result<Vec<(MonitorId, MonitorState)>> {
        incidents::states(&self.pool, None).await
    }

    async fn account_states(&self, account: AccountId) -> Result<Vec<(MonitorId, MonitorState)>> {
        incidents::states(&self.pool, Some(account)).await
    }

    async fn monitor_state(
        &self,
        account: AccountId,
        monitor: MonitorId,
    ) -> Result<Option<MonitorState>> {
        incidents::state(&self.pool, account, monitor).await
    }

    async fn open_incident(
        &self,
        incident: &Incident,
        state: &MonitorState,
        outbox: Option<&NewOutbox>,
    ) -> Result<(IncidentRecord, Option<OutboxId>)> {
        let mut tx = self.begin_write().await?;
        self.guard_state(&mut tx, incident.monitor).await?;
        let opened = open_with_outbox(&mut tx, incident, state, outbox).await?;
        tx.commit().await?;
        Ok(opened)
    }

    async fn resolve_incident(
        &self,
        monitor: MonitorId,
        at: Timestamp,
        state: &MonitorState,
        outbox: Option<&NewOutbox>,
    ) -> Result<(Option<IncidentRecord>, Option<OutboxId>)> {
        let mut tx = self.begin_write().await?;
        self.guard_state(&mut tx, monitor).await?;
        let resolved = resolve_with_outbox(&mut tx, monitor, at, state, outbox).await?;
        tx.commit().await?;
        Ok(resolved)
    }

    async fn append_agent_result(&self, result: &CheckResult, maintenance: bool) -> Result<()> {
        let mut tx = self.begin_write().await?;
        results::lock_agent_results(&mut tx, std::slice::from_ref(result)).await?;
        if results::lock_assigned(&mut tx, result.monitor, result.location).await? {
            results::append(&mut tx, result, Counts::in_maintenance(maintenance)).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn record_agent_observation(
        &self,
        result: &CheckResult,
        state: &MonitorState,
    ) -> Result<()> {
        let mut tx = self.begin_write().await?;
        results::lock_agent_results(&mut tx, std::slice::from_ref(result)).await?;
        self.guard_state(&mut tx, result.monitor).await?;
        if !results::lock_assigned(&mut tx, result.monitor, result.location).await? {
            return Err(StorageError::NotFound);
        }
        results::append(&mut tx, result, Counts::Fully).await?;
        incidents::save_state(&mut tx, result.monitor, state).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn open_agent_incident(
        &self,
        agent: LocationId,
        incident: &Incident,
        state: &MonitorState,
        outbox: Option<&NewOutbox>,
    ) -> Result<(IncidentRecord, Option<OutboxId>)> {
        let mut tx = self.begin_write().await?;
        self.guard_state(&mut tx, incident.monitor).await?;
        if !results::lock_assigned(&mut tx, incident.monitor, agent).await? {
            return Err(StorageError::NotFound);
        }
        let opened = open_with_outbox(&mut tx, incident, state, outbox).await?;
        tx.commit().await?;
        Ok(opened)
    }

    async fn resolve_agent_incident(
        &self,
        agent: LocationId,
        monitor: MonitorId,
        at: Timestamp,
        state: &MonitorState,
        outbox: Option<&NewOutbox>,
    ) -> Result<(Option<IncidentRecord>, Option<OutboxId>)> {
        let mut tx = self.begin_write().await?;
        self.guard_state(&mut tx, monitor).await?;
        if !results::lock_assigned(&mut tx, monitor, agent).await? {
            return Err(StorageError::NotFound);
        }
        let resolved = resolve_with_outbox(&mut tx, monitor, at, state, outbox).await?;
        tx.commit().await?;
        Ok(resolved)
    }

    async fn open_incident_for(
        &self,
        account: AccountId,
        monitor: MonitorId,
    ) -> Result<Option<IncidentRecord>> {
        incidents::open_for(&self.pool, account, monitor).await
    }

    async fn incident(&self, account: AccountId, id: IncidentId) -> Result<IncidentRecord> {
        incidents::get(&self.pool, account, id).await
    }

    async fn incidents(&self, account: AccountId, page: Page) -> Result<Vec<IncidentRecord>> {
        incidents::list(&self.pool, account, &IncidentFilter::default(), page).await
    }

    async fn filtered_incidents(
        &self,
        account: AccountId,
        filter: &IncidentFilter,
        page: Page,
    ) -> Result<Vec<IncidentRecord>> {
        incidents::list(&self.pool, account, filter, page).await
    }

    async fn incident_counts(
        &self,
        account: AccountId,
        filter: &IncidentFilter,
    ) -> Result<IncidentCounts> {
        incidents::counts(&self.pool, account, filter).await
    }

    async fn monitor_incidents(
        &self,
        account: AccountId,
        monitor: MonitorId,
        page: Page,
    ) -> Result<Vec<IncidentRecord>> {
        let mut conn = self.pool.acquire().await?;
        ensure_monitor(&mut conn, account, monitor).await?;
        incidents::list_for_monitor(&mut conn, monitor, page).await
    }

    async fn recent_incidents(
        &self,
        account: AccountId,
        monitors: &[MonitorId],
        since: Timestamp,
        limit: u32,
    ) -> Result<Vec<(IncidentRecord, Vec<IncidentNote>)>> {
        let mut conn = self.pool.acquire().await?;
        incidents::recent(&mut conn, account, monitors, since, limit).await
    }

    async fn add_incident_note(
        &self,
        account: AccountId,
        incident: IncidentId,
        at: Timestamp,
        body: &str,
    ) -> Result<IncidentNote> {
        incidents::add_note(&self.pool, account, incident, at, body).await
    }

    async fn incident_notes(
        &self,
        account: AccountId,
        incident: IncidentId,
    ) -> Result<Vec<IncidentNote>> {
        let mut conn = self.pool.acquire().await?;
        incidents::get(&mut *conn, account, incident).await?;
        incidents::notes(&mut conn, incident).await
    }

    async fn delete_incident_note(&self, account: AccountId, id: NoteId) -> Result<()> {
        incidents::delete_note(&self.pool, account, id).await
    }

    async fn claim_outbox(
        &self,
        owner: &SenderId,
        epoch: Option<u64>,
        token: &ClaimToken,
        now: Timestamp,
        limit: u32,
    ) -> Result<OutboxClaim> {
        let mut tx = self.begin_write().await?;
        let claim = outbox::claim(&mut tx, owner, epoch, token, now, limit).await?;
        tx.commit().await?;
        Ok(claim)
    }

    async fn fence_outbox(
        &self,
        id: OutboxId,
        owner: &SenderId,
        token: &ClaimToken,
        now: Timestamp,
    ) -> Result<bool> {
        outbox::fence(&self.pool, id, owner, token, now).await
    }

    async fn outbox_sent(
        &self,
        id: OutboxId,
        owner: &SenderId,
        token: &ClaimToken,
        now: Timestamp,
    ) -> Result<bool> {
        outbox::sent(&self.pool, id, owner, token, now).await
    }

    async fn outbox_progress(&self, id: OutboxId) -> Result<OutboxProgress> {
        outbox::progress(&self.pool, id).await
    }

    async fn monitor_outbox(&self, monitor: MonitorId, page: Page) -> Result<Vec<OutboxEntry>> {
        outbox::for_monitor(&self.pool, monitor, page).await
    }

    async fn prune_outbox(&self, before: Timestamp) -> Result<OutboxPruned> {
        let mut tx = self.begin_write().await?;
        let pruned = outbox::prune(&mut tx, before).await?;
        tx.commit().await?;
        Ok(pruned)
    }

    async fn create_channel(
        &self,
        account: AccountId,
        channel: &ChannelInput,
        now: Timestamp,
    ) -> Result<Channel> {
        channels::create(&self.pool, account, channel, now).await
    }

    async fn channel(&self, account: AccountId, id: ChannelId) -> Result<Channel> {
        channels::get(&self.pool, account, id).await
    }

    async fn channels(&self, account: AccountId) -> Result<Vec<Channel>> {
        channels::list(&self.pool, account).await
    }

    async fn update_channel(
        &self,
        account: AccountId,
        id: ChannelId,
        channel: &ChannelInput,
        now: Timestamp,
    ) -> Result<Channel> {
        channels::update(&self.pool, account, id, channel, now).await
    }

    async fn delete_channel(&self, account: AccountId, id: ChannelId) -> Result<()> {
        channels::delete(&self.pool, account, id).await
    }

    async fn set_monitor_channels(
        &self,
        account: AccountId,
        monitor: MonitorId,
        ids: &[ChannelId],
    ) -> Result<()> {
        let mut tx = self.begin_write().await?;
        ensure_monitor(&mut tx, account, monitor).await?;
        channels::set_for_monitor(&mut tx, account, monitor, ids).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn add_monitor_channel(
        &self,
        account: AccountId,
        monitor: MonitorId,
        channel: ChannelId,
    ) -> Result<bool> {
        let mut tx = self.begin_write().await?;
        ensure_monitor(&mut tx, account, monitor).await?;
        let added = channels::add_to_monitor(&mut tx, account, monitor, channel).await?;
        tx.commit().await?;
        Ok(added)
    }

    async fn monitor_channels(
        &self,
        account: AccountId,
        monitor: MonitorId,
    ) -> Result<Vec<Channel>> {
        let mut conn = self.pool.acquire().await?;
        ensure_monitor(&mut conn, account, monitor).await?;
        channels::for_monitor(&mut conn, account, monitor).await
    }

    async fn channel_links(&self, account: AccountId) -> Result<Vec<(MonitorId, ChannelId)>> {
        channels::links(&self.pool, account).await
    }

    async fn record_delivery(&self, delivery: &NewDelivery) -> Result<Delivery> {
        let mut tx = self.begin_write().await?;
        let record = channels::record_delivery(&mut tx, delivery).await?;
        tx.commit().await?;
        Ok(record)
    }

    async fn deliveries(&self, account: AccountId, page: Page) -> Result<Vec<Delivery>> {
        channels::deliveries(&self.pool, account, page).await
    }

    async fn count_monthly_deliveries(
        &self,
        account: AccountId,
        channel_kind: &str,
        at: Timestamp,
    ) -> Result<u32> {
        channels::count_monthly(&self.pool, account, channel_kind, at).await
    }

    async fn prune_deliveries(&self, before: Timestamp) -> Result<u64> {
        channels::prune_deliveries(&self.pool, before).await
    }

    async fn create_status_page(
        &self,
        account: AccountId,
        page: &StatusPageInput,
        now: Timestamp,
    ) -> Result<StatusPage> {
        let mut tx = self.begin_write().await?;
        let page = pages::create(&mut tx, account, page, now).await?;
        tx.commit().await?;
        Ok(page)
    }

    async fn status_page(&self, account: AccountId, id: StatusPageId) -> Result<StatusPage> {
        pages::get(&self.pool, account, id).await
    }

    async fn status_pages(&self, account: AccountId) -> Result<Vec<StatusPage>> {
        pages::list(&self.pool, account).await
    }

    async fn update_status_page(
        &self,
        account: AccountId,
        id: StatusPageId,
        page: &StatusPageInput,
        now: Timestamp,
    ) -> Result<StatusPage> {
        let mut conn = self.pool.acquire().await?;
        pages::update(&mut conn, account, id, page, now).await
    }

    async fn replace_status_page(
        &self,
        account: AccountId,
        id: StatusPageId,
        page: &StatusPageInput,
        layout: &PageLayout,
        now: Timestamp,
    ) -> Result<StatusPage> {
        layout.check()?;
        let mut tx = self.begin_write().await?;
        let updated = pages::update(&mut tx, account, id, page, now).await?;
        match layout {
            PageLayout::Monitors(monitors) => {
                pages::set_monitors(&mut tx, account, id, monitors).await?;
            }
            PageLayout::Sections(sections) => {
                pages::set_sections(&mut tx, account, id, sections).await?;
            }
        }
        tx.commit().await?;
        Ok(updated)
    }

    async fn delete_status_page(&self, account: AccountId, id: StatusPageId) -> Result<()> {
        pages::delete(&self.pool, account, id).await
    }

    async fn status_page_by_slug(&self, slug: &str) -> Result<Option<StatusPage>> {
        pages::by_slug(&self.pool, slug).await
    }

    async fn status_page_by_hostname(&self, hostname: &str) -> Result<Option<StatusPage>> {
        pages::by_hostname(&self.pool, hostname).await
    }

    async fn set_status_page_monitors(
        &self,
        account: AccountId,
        page: StatusPageId,
        monitors: &[StatusPageMonitor],
    ) -> Result<()> {
        pages::check_monitors(monitors)?;
        let mut tx = self.begin_write().await?;
        pages::get(&mut *tx, account, page).await?;
        pages::set_monitors(&mut tx, account, page, monitors).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn status_page_monitors(
        &self,
        account: AccountId,
        page: StatusPageId,
    ) -> Result<Vec<StatusPageMonitor>> {
        let mut conn = self.pool.acquire().await?;
        pages::get(&mut *conn, account, page).await?;
        pages::monitors(&mut conn, page).await
    }

    async fn status_page_sections(
        &self,
        account: AccountId,
        page: StatusPageId,
    ) -> Result<Vec<StatusPageSection>> {
        let mut conn = self.pool.acquire().await?;
        pages::get(&mut *conn, account, page).await?;
        pages::sections(&mut conn, page).await
    }

    async fn set_status_page_sections(
        &self,
        account: AccountId,
        page: StatusPageId,
        sections: &[SectionInput],
    ) -> Result<()> {
        pages::check_sections(sections)?;
        let mut tx = self.begin_write().await?;
        pages::get(&mut *tx, account, page).await?;
        pages::set_sections(&mut tx, account, page, sections).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn create_group(
        &self,
        account: AccountId,
        name: &str,
        now: Timestamp,
    ) -> Result<MonitorGroup> {
        let mut tx = self.begin_write().await?;
        let group = groups::create_group(&mut tx, account, name, now).await?;
        tx.commit().await?;
        Ok(group)
    }

    async fn groups(&self, account: AccountId) -> Result<Vec<MonitorGroup>> {
        groups::groups(&self.pool, account).await
    }

    async fn rename_group(
        &self,
        account: AccountId,
        id: MonitorGroupId,
        name: &str,
        now: Timestamp,
    ) -> Result<MonitorGroup> {
        groups::rename_group(&self.pool, account, id, name, now).await
    }

    async fn reorder_groups(
        &self,
        account: AccountId,
        order: &[MonitorGroupId],
        now: Timestamp,
    ) -> Result<()> {
        let mut tx = self.begin_write().await?;
        groups::reorder_groups(&mut tx, account, order, now).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn delete_group(&self, account: AccountId, id: MonitorGroupId) -> Result<()> {
        groups::delete_group(&self.pool, account, id).await
    }

    async fn set_monitors_group(
        &self,
        account: AccountId,
        monitors: &[MonitorId],
        group: Option<MonitorGroupId>,
        now: Timestamp,
    ) -> Result<()> {
        let mut tx = self.begin_write().await?;
        groups::set_monitors_group(&mut tx, account, monitors, group, now).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn create_tag(&self, account: AccountId, name: &str, now: Timestamp) -> Result<Tag> {
        let mut tx = self.begin_write().await?;
        let tag = groups::create_tag(&mut tx, account, name, now).await?;
        tx.commit().await?;
        Ok(tag)
    }

    async fn tags(&self, account: AccountId) -> Result<Vec<Tag>> {
        groups::tags(&self.pool, account).await
    }

    async fn rename_tag(&self, account: AccountId, id: TagId, name: &str) -> Result<Tag> {
        groups::rename_tag(&self.pool, account, id, name).await
    }

    async fn delete_tag(&self, account: AccountId, id: TagId) -> Result<()> {
        groups::delete_tag(&self.pool, account, id).await
    }

    async fn monitor_tags(&self, account: AccountId) -> Result<Vec<(MonitorId, TagId)>> {
        groups::monitor_tags(&self.pool, account).await
    }

    async fn set_monitor_tags(
        &self,
        account: AccountId,
        monitor: MonitorId,
        tags: &[TagId],
    ) -> Result<()> {
        let mut tx = self.begin_write().await?;
        groups::set_monitor_tags(&mut tx, account, monitor, tags).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn tag_monitors(
        &self,
        account: AccountId,
        monitors: &[MonitorId],
        tag: TagId,
    ) -> Result<()> {
        let mut tx = self.begin_write().await?;
        groups::tag_monitors(&mut tx, account, monitors, tag, true).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn untag_monitors(
        &self,
        account: AccountId,
        monitors: &[MonitorId],
        tag: TagId,
    ) -> Result<()> {
        let mut tx = self.begin_write().await?;
        groups::tag_monitors(&mut tx, account, monitors, tag, false).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn set_monitors_paused(
        &self,
        account: AccountId,
        monitors: &[MonitorId],
        paused: bool,
        now: Timestamp,
    ) -> Result<Vec<MonitorId>> {
        let mut tx = self.begin_write().await?;
        let changed = groups::set_monitors_paused(&mut tx, account, monitors, paused, now).await?;
        tx.commit().await?;
        Ok(changed)
    }

    async fn delete_monitors(&self, account: AccountId, monitors: &[MonitorId]) -> Result<()> {
        let begun = self.delete_results_first(account, monitors).await?;
        let mut tx = self.begin_write().await?;
        groups::delete_monitors(&mut tx, account, monitors, begun).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn monitor_summaries(
        &self,
        account: AccountId,
        recent: u32,
        now: Timestamp,
    ) -> Result<Vec<MonitorSummary>> {
        let mut conn = self.pool.acquire().await?;
        dashboard::summaries(&mut conn, account, recent, now).await
    }

    async fn hourly_buckets(
        &self,
        account: AccountId,
        monitors: &[MonitorId],
        hours: u32,
        now: Timestamp,
    ) -> Result<Vec<(MonitorId, Vec<RollupBucket>)>> {
        let mut conn = self.pool.acquire().await?;
        dashboard::buckets(&mut conn, account, monitors, hours, dashboard::HOURLY, now).await
    }

    async fn daily_buckets(
        &self,
        account: AccountId,
        monitors: &[MonitorId],
        days: u32,
        now: Timestamp,
    ) -> Result<Vec<(MonitorId, Vec<RollupBucket>)>> {
        let mut conn = self.pool.acquire().await?;
        dashboard::buckets(&mut conn, account, monitors, days, dashboard::DAILY, now).await
    }

    async fn search(&self, account: AccountId, query: &str, limit: u32) -> Result<Vec<SearchHit>> {
        let mut conn = self.pool.acquire().await?;
        dashboard::search(&mut conn, account, query, limit).await
    }

    async fn create_maintenance(
        &self,
        account: AccountId,
        window: &MaintenanceInput,
        now: Timestamp,
    ) -> Result<MaintenanceWindow> {
        let mut tx = self.begin_write().await?;
        let window = maintenance::create(&mut tx, account, window, now).await?;
        tx.commit().await?;
        Ok(window)
    }

    async fn maintenance(
        &self,
        account: AccountId,
        id: MaintenanceId,
    ) -> Result<MaintenanceWindow> {
        let mut conn = self.pool.acquire().await?;
        maintenance::get(&mut conn, account, id).await
    }

    async fn maintenance_windows(
        &self,
        account: AccountId,
        filter: MaintenanceFilter,
        page: Page,
    ) -> Result<Vec<MaintenanceWindow>> {
        let mut conn = self.pool.acquire().await?;
        maintenance::list(&mut conn, account, filter, page).await
    }

    async fn update_maintenance(
        &self,
        account: AccountId,
        id: MaintenanceId,
        window: &MaintenanceInput,
        now: Timestamp,
    ) -> Result<MaintenanceWindow> {
        let mut tx = self.begin_write().await?;
        let window = maintenance::update(&mut tx, account, id, window, now).await?;
        tx.commit().await?;
        Ok(window)
    }

    async fn delete_maintenance(&self, account: AccountId, id: MaintenanceId) -> Result<()> {
        maintenance::delete(&self.pool, account, id).await
    }

    async fn monitors_in_maintenance(
        &self,
        account: AccountId,
        now: Timestamp,
    ) -> Result<Vec<MonitorId>> {
        maintenance::covered(&self.pool, account, now).await
    }

    async fn current_maintenance(&self, now: Timestamp) -> Result<Vec<MaintenanceWindow>> {
        let mut conn = self.pool.acquire().await?;
        maintenance::current(&mut conn, now).await
    }

    async fn claim_maintenance_start(
        &self,
        id: MaintenanceId,
        starts_at: Timestamp,
        ends_at: Timestamp,
        clock: ClaimClock,
    ) -> Result<bool> {
        // Hold the row (in SQLite, the write lock) first, so the database's
        // clock is read after any wait for it.
        let mut tx = self.begin_write().await?;
        sqlx::query(LOCK_MAINTENANCE)
            .bind(sql_id(id.get()))
            .fetch_optional(&mut *tx)
            .await?;
        let claimed = maintenance::claim_start(&mut tx, id, starts_at, ends_at, clock).await?;
        tx.commit().await?;
        Ok(claimed)
    }

    async fn status_page_maintenance(
        &self,
        account: AccountId,
        page: StatusPageId,
        now: Timestamp,
    ) -> Result<Vec<MaintenanceWindow>> {
        let mut conn = self.pool.acquire().await?;
        pages::get(&mut *conn, account, page).await?;
        maintenance::for_page(&mut conn, page, now).await
    }

    async fn subscribe(
        &self,
        account: AccountId,
        page: StatusPageId,
        email: &str,
        nonce: &[u8],
        now: Timestamp,
    ) -> Result<Subscription> {
        let mut tx = self.begin_write().await?;
        pages::get(&mut *tx, account, page).await?;
        let subscription = subscribers::subscribe(&mut tx, page, email, nonce, now).await?;
        tx.commit().await?;
        Ok(subscription)
    }

    async fn claim_confirmation(
        &self,
        id: SubscriberId,
        clock: ClaimClock,
        cooldown: Duration,
    ) -> Result<Option<Timestamp>> {
        // Hold the row (in SQLite, the write lock) first, so the database's
        // clock is read after any wait for it.
        let mut tx = self.begin_write().await?;
        sqlx::query(LOCK_SUBSCRIBER)
            .bind(sql_id(id.get()))
            .fetch_optional(&mut *tx)
            .await?;
        let at = subscribers::claim_confirmation(&mut tx, id, clock, cooldown).await?;
        tx.commit().await?;
        Ok(at)
    }

    async fn unclaim_confirmation(
        &self,
        id: SubscriberId,
        claimed_at: Timestamp,
        previous: Option<Timestamp>,
    ) -> Result<()> {
        subscribers::unclaim_confirmation(&self.pool, id, claimed_at, previous).await
    }

    async fn subscriber(&self, id: SubscriberId) -> Result<Option<Subscriber>> {
        let mut conn = self.pool.acquire().await?;
        subscribers::get(&mut conn, id).await
    }

    async fn confirm_subscriber(&self, id: SubscriberId, at: Timestamp) -> Result<Subscriber> {
        let mut tx = self.begin_write().await?;
        let subscriber = subscribers::confirm(&mut tx, id, at).await?;
        tx.commit().await?;
        Ok(subscriber)
    }

    async fn delete_subscriber(&self, id: SubscriberId) -> Result<bool> {
        subscribers::delete(&self.pool, id).await
    }

    async fn page_subscribers(
        &self,
        account: AccountId,
        page: StatusPageId,
        paging: Page,
    ) -> Result<Vec<Subscriber>> {
        let mut conn = self.pool.acquire().await?;
        pages::get(&mut *conn, account, page).await?;
        subscribers::for_page(&mut conn, page, paging).await
    }

    async fn count_subscribers(&self, account: AccountId) -> Result<u32> {
        subscribers::count(&self.pool, account).await
    }

    async fn remove_page_subscriber(
        &self,
        account: AccountId,
        page: StatusPageId,
        id: SubscriberId,
    ) -> Result<()> {
        subscribers::remove(&self.pool, account, page, id).await
    }

    async fn monitor_subscribers(&self, monitor: MonitorId) -> Result<Vec<SubscriberTarget>> {
        subscribers::for_monitor(&self.pool, monitor).await
    }

    async fn maintenance_subscribers(&self, id: MaintenanceId) -> Result<Vec<SubscriberTarget>> {
        subscribers::for_maintenance(&self.pool, id).await
    }

    async fn prune_unconfirmed_subscribers(&self, before: Timestamp) -> Result<u64> {
        subscribers::prune_unconfirmed(&self.pool, before).await
    }

    async fn server_secret(&self, name: &str, candidate: &[u8]) -> Result<Vec<u8>> {
        subscribers::server_secret(&self.pool, name, candidate).await
    }

    async fn setting(&self, account: AccountId, key: &str) -> Result<Option<Value>> {
        settings::get(&self.pool, account, key).await
    }

    async fn settings(&self, account: AccountId) -> Result<Vec<(String, Value)>> {
        settings::list(&self.pool, account).await
    }

    async fn set_setting(&self, account: AccountId, key: &str, value: &Value) -> Result<()> {
        settings::set(&self.pool, account, key, value).await
    }

    async fn delete_setting(&self, account: AccountId, key: &str) -> Result<bool> {
        settings::delete(&self.pool, account, key).await
    }

    async fn setting_and_theme_shown(
        &self,
        account: AccountId,
        key: &str,
    ) -> Result<(Option<Value>, bool)> {
        settings::with_theme_shown(&self.pool, account, key).await
    }
}

/// Opens the incident, writes its outbox row if there is a draft, and saves
/// the state, in the caller's transaction.
async fn open_with_outbox(
    conn: &mut Conn,
    incident: &Incident,
    state: &MonitorState,
    outbox: Option<&NewOutbox>,
) -> Result<(IncidentRecord, Option<OutboxId>)> {
    let record = incidents::open(&mut *conn, incident).await?;
    let id = match outbox {
        Some(draft) => Some(outbox::insert_opened(&mut *conn, &record, draft).await?),
        None => None,
    };
    incidents::save_state(conn, incident.monitor, state).await?;
    Ok((record, id))
}

/// Resolves the open incident, writes the recovery's outbox row if there is
/// a draft and an incident was resolved, and saves the state, in the
/// caller's transaction.
async fn resolve_with_outbox(
    conn: &mut Conn,
    monitor: MonitorId,
    at: Timestamp,
    state: &MonitorState,
    outbox: Option<&NewOutbox>,
) -> Result<(Option<IncidentRecord>, Option<OutboxId>)> {
    let record = incidents::resolve(&mut *conn, monitor, at).await?;
    let id = match (outbox, &record) {
        (Some(draft), Some(resolved)) => {
            Some(outbox::insert_resolved(&mut *conn, monitor, at, resolved, draft).await?)
        }
        _ => None,
    };
    incidents::save_state(conn, monitor, state).await?;
    Ok((record, id))
}

/// Fails, so the caller's transaction rolls back, if the account had
/// owners before the change and has none now.
async fn keep_an_owner(
    tx: &mut sqlx::Transaction<'static, Db>,
    account: AccountId,
    before: u64,
) -> Result<()> {
    if before > 0 && accounts::count_owners(&mut **tx, account).await? == 0 {
        return Err(StorageError::Conflict(ConflictKind::LastOwner));
    }
    Ok(())
}
