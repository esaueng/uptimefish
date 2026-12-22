//! Monitors and heartbeat ping tokens.

use std::num::NonZeroU32;
use std::time::Duration;

use sqlx::FromRow;
use sqlx::types::Json;
use uptimefish_core::{Check, Interval, LocationId, Monitor, MonitorId, MonitorState, Timestamp};

use super::{Conn, LOCK_MONITOR, Pool, id_from, incidents, lock_row, ms, one, sql_id, time};
use crate::error::{Result, StorageError};
use crate::id::{AccountId, MonitorGroupId};
use crate::{MonitorRecord, TokenHash};

macro_rules! columns {
    () => {
        "id, account_id, name, check_config, interval_secs, timeout_ms, failure_threshold, \
         paused, ping_token_hash IS NOT NULL AS has_ping_token, last_ping_at, created_at, \
         updated_at, group_id, location_id"
    };
}

#[derive(FromRow)]
struct MonitorRow {
    id: i64,
    account_id: i64,
    name: String,
    check_config: Json<Check>,
    interval_secs: i64,
    timeout_ms: i64,
    failure_threshold: i64,
    paused: bool,
    has_ping_token: bool,
    last_ping_at: Option<i64>,
    created_at: i64,
    updated_at: i64,
    group_id: Option<i64>,
    location_id: Option<i64>,
}

impl MonitorRow {
    fn into_record(self) -> Result<MonitorRecord> {
        let interval = u32::try_from(self.interval_secs)
            .ok()
            .and_then(|secs| Interval::from_secs(secs).ok())
            .ok_or(StorageError::bad_value("interval"))?;
        let timeout = u64::try_from(self.timeout_ms)
            .map(Duration::from_millis)
            .map_err(|_| StorageError::bad_value("timeout"))?;
        let failure_threshold = u32::try_from(self.failure_threshold)
            .ok()
            .and_then(NonZeroU32::new)
            .ok_or(StorageError::bad_value("failure threshold"))?;
        Ok(MonitorRecord {
            account: AccountId(id_from(self.account_id)),
            monitor: Monitor {
                id: MonitorId(id_from(self.id)),
                name: self.name,
                check: self.check_config.0,
                interval,
                timeout,
                failure_threshold,
                paused: self.paused,
            },
            group: self.group_id.map(|id| MonitorGroupId(id_from(id))),
            created_at: time(self.created_at),
            updated_at: time(self.updated_at),
            has_ping_token: self.has_ping_token,
            last_ping_at: self.last_ping_at.map(time),
            location: self.location_id.map(|id| LocationId(id_from(id))),
        })
    }
}

fn timeout_ms(monitor: &Monitor) -> i64 {
    i64::try_from(monitor.timeout.as_millis()).unwrap_or(i64::MAX)
}

/// `location`, if set, must be one of the account's agents, or the insert
/// matches nothing and fails with `NotFound`.
pub(super) async fn create(
    pool: &Pool,
    account: AccountId,
    monitor: &Monitor,
    ping_token: Option<&TokenHash>,
    location: Option<LocationId>,
    now: Timestamp,
) -> Result<MonitorRecord> {
    let row: MonitorRow = sqlx::query_as(concat!(
        "INSERT INTO monitors (account_id, name, check_config, interval_secs, timeout_ms, \
         failure_threshold, paused, ping_token_hash, created_at, updated_at, location_id) \
         SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9, $9, $10 \
         WHERE $10 IS NULL OR EXISTS (SELECT 1 FROM agents WHERE id = $10 AND account_id = $1) \
         RETURNING ",
        columns!()
    ))
    .bind(sql_id(account.get()))
    .bind(&monitor.name)
    .bind(Json(&monitor.check))
    .bind(i64::from(monitor.interval.as_secs()))
    .bind(timeout_ms(monitor))
    .bind(i64::from(monitor.failure_threshold.get()))
    .bind(monitor.paused)
    .bind(ping_token.map(|t| t.as_bytes().as_slice()))
    .bind(ms(now))
    .bind(location.map(|l| sql_id(l.get())))
    .fetch_one(pool)
    .await?;
    row.into_record()
}

/// `NotFound` unless the monitor, and the agent if one is given, are in
/// the account.
pub(super) async fn set_location(
    pool: &Pool,
    account: AccountId,
    id: MonitorId,
    location: Option<LocationId>,
    now: Timestamp,
) -> Result<MonitorRecord> {
    let row: MonitorRow = sqlx::query_as(concat!(
        "UPDATE monitors SET location_id = $1, updated_at = $2 \
         WHERE id = $3 AND account_id = $4 \
         AND ($1 IS NULL OR EXISTS (SELECT 1 FROM agents WHERE id = $1 AND account_id = $4)) \
         RETURNING ",
        columns!()
    ))
    .bind(location.map(|l| sql_id(l.get())))
    .bind(ms(now))
    .bind(sql_id(id.get()))
    .bind(sql_id(account.get()))
    .fetch_one(pool)
    .await?;
    row.into_record()
}

/// The monitors assigned to an agent, paused or not, by id.
pub(super) async fn assigned_to(
    conn: &mut Conn,
    account: AccountId,
    agent: LocationId,
) -> Result<Vec<MonitorRecord>> {
    let rows: Vec<MonitorRow> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM monitors WHERE location_id = $1 AND account_id = $2 ORDER BY id"
    ))
    .bind(sql_id(agent.get()))
    .bind(sql_id(account.get()))
    .fetch_all(conn)
    .await?;
    rows.into_iter().map(MonitorRow::into_record).collect()
}

pub(super) async fn get(pool: &Pool, account: AccountId, id: MonitorId) -> Result<MonitorRecord> {
    let row: MonitorRow = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM monitors WHERE id = $1 AND account_id = $2"
    ))
    .bind(sql_id(id.get()))
    .bind(sql_id(account.get()))
    .fetch_one(pool)
    .await?;
    row.into_record()
}

pub(super) async fn list(pool: &Pool, account: AccountId) -> Result<Vec<MonitorRecord>> {
    let rows: Vec<MonitorRow> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM monitors WHERE account_id = $1 ORDER BY id"
    ))
    .bind(sql_id(account.get()))
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(MonitorRow::into_record).collect()
}

pub(super) async fn count(pool: &Pool, account: AccountId) -> Result<u32> {
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM monitors WHERE account_id = $1")
        .bind(sql_id(account.get()))
        .fetch_one(pool)
        .await?;
    Ok(u32::try_from(n).unwrap_or(u32::MAX))
}

/// Replaces the settings. A change between a heartbeat and an active check
/// also starts the saved state over ([`MonitorState::start_over`]) and
/// forgets the last ping, in the same transaction, so nothing ever reads
/// the new kind of check with the old one's failures or pings. The monitor
/// row is locked first, then the state row, as the engine's incident
/// writes do, and the state is worked out from what is saved when the
/// lock is held: what the engine saved before, such as an open outage, is
/// kept.
pub(super) async fn update(
    conn: &mut Conn,
    account: AccountId,
    monitor: &Monitor,
    now: Timestamp,
) -> Result<MonitorRecord> {
    let id = sql_id(monitor.id.get());
    lock_row(conn, LOCK_MONITOR, id).await?;
    let (old,): (Json<Check>,) =
        sqlx::query_as("SELECT check_config FROM monitors WHERE id = $1 AND account_id = $2")
            .bind(id)
            .bind(sql_id(account.get()))
            .fetch_one(&mut *conn)
            .await?;
    let switched = old.0.is_active() != monitor.check.is_active();
    let row: MonitorRow = sqlx::query_as(concat!(
        "UPDATE monitors SET name = $1, check_config = $2, interval_secs = $3, timeout_ms = $4, \
         failure_threshold = $5, paused = $6, updated_at = $7, \
         last_ping_at = CASE WHEN $10 THEN NULL ELSE last_ping_at END \
         WHERE id = $8 AND account_id = $9 RETURNING ",
        columns!()
    ))
    .bind(&monitor.name)
    .bind(Json(&monitor.check))
    .bind(i64::from(monitor.interval.as_secs()))
    .bind(timeout_ms(monitor))
    .bind(i64::from(monitor.failure_threshold.get()))
    .bind(monitor.paused)
    .bind(ms(now))
    .bind(id)
    .bind(sql_id(account.get()))
    .bind(switched)
    .fetch_one(&mut *conn)
    .await?;
    if switched {
        let saved: Option<(Json<MonitorState>,)> = sqlx::query_as(super::LOCK_STATE)
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
        if let Some((Json(mut state),)) = saved {
            state.start_over(now, monitor.paused);
            incidents::save_state(conn, monitor.id, &state).await?;
        }
    }
    row.into_record()
}

pub(super) async fn delete(pool: &Pool, account: AccountId, id: MonitorId) -> Result<()> {
    let done = sqlx::query("DELETE FROM monitors WHERE id = $1 AND account_id = $2")
        .bind(sql_id(id.get()))
        .bind(sql_id(account.get()))
        .execute(pool)
        .await?;
    one(done.rows_affected())
}

pub(super) async fn set_ping_token(
    pool: &Pool,
    account: AccountId,
    id: MonitorId,
    token: Option<&TokenHash>,
    now: Timestamp,
) -> Result<()> {
    let done = sqlx::query(
        "UPDATE monitors SET ping_token_hash = $1, updated_at = $2 \
         WHERE id = $3 AND account_id = $4",
    )
    .bind(token.map(|t| t.as_bytes().as_slice()))
    .bind(ms(now))
    .bind(sql_id(id.get()))
    .bind(sql_id(account.get()))
    .execute(pool)
    .await?;
    one(done.rows_affected())
}

pub(super) async fn by_ping_token(pool: &Pool, token: &TokenHash) -> Result<Option<MonitorRecord>> {
    let row: Option<MonitorRow> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM monitors WHERE ping_token_hash = $1"
    ))
    .bind(token.as_bytes().as_slice())
    .fetch_optional(pool)
    .await?;
    row.map(MonitorRow::into_record).transpose()
}

/// Pings can arrive out of order; the latest time wins.
pub(super) async fn record_ping(pool: &Pool, id: MonitorId, at: Timestamp) -> Result<()> {
    let done = sqlx::query(
        "UPDATE monitors SET last_ping_at = \
         CASE WHEN last_ping_at IS NULL OR last_ping_at < $1 THEN $1 ELSE last_ping_at END \
         WHERE id = $2",
    )
    .bind(ms(at))
    .bind(sql_id(id.get()))
    .execute(pool)
    .await?;
    one(done.rows_affected())
}

/// [`active`], each with its saved state, read in one statement, so the
/// pair is consistent: a change of check kind and the state it started
/// over commit together (see [`update`]).
pub(super) async fn active_with_states(
    pool: &Pool,
) -> Result<Vec<(MonitorRecord, Option<MonitorState>)>> {
    #[derive(FromRow)]
    struct Row {
        #[sqlx(flatten)]
        monitor: MonitorRow,
        state: Option<Json<MonitorState>>,
    }
    let rows: Vec<Row> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        ", s.state FROM monitors LEFT JOIN monitor_states s ON s.monitor_id = monitors.id \
         WHERE paused = FALSE ORDER BY id"
    ))
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|row| Ok((row.monitor.into_record()?, row.state.map(|state| state.0))))
        .collect()
}

pub(super) async fn active(pool: &Pool) -> Result<Vec<MonitorRecord>> {
    let rows: Vec<MonitorRow> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM monitors WHERE paused = FALSE ORDER BY id"
    ))
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(MonitorRow::into_record).collect()
}

pub(super) async fn active_one(pool: &Pool, id: MonitorId) -> Result<Option<MonitorRecord>> {
    let row: Option<MonitorRow> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM monitors WHERE id = $1 AND paused = FALSE"
    ))
    .bind(sql_id(id.get()))
    .fetch_optional(pool)
    .await?;
    row.map(MonitorRow::into_record).transpose()
}
