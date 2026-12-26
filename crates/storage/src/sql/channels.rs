//! Notification channels, their links to monitors, and the delivery log.

use std::collections::BTreeSet;

use serde_json::Value;
use sqlx::FromRow;
use sqlx::types::Json;
use uptimefish_core::{MonitorId, Timestamp};

use super::{Conn, LOCK_MONITOR, Pool, count, id_from, lock_row, ms, one, sql_id, time};
use crate::account::check_name;
use crate::calendar::month_bounds;
use crate::channel::check_code;
use crate::error::{ConflictKind, Result, StorageError};
use crate::id::{AccountId, ChannelId, DeliveryId, IncidentId, OutboxId, SubscriberId};
use crate::outbox::sql_epoch;
use crate::{Channel, ChannelConfig, ChannelInput, Delivery, DeliveryKey, NewDelivery, Page};

macro_rules! columns {
    () => {
        "id, account_id, name, kind, config, enabled, created_at, updated_at"
    };
}

#[derive(FromRow)]
struct ChannelRow {
    id: i64,
    account_id: i64,
    name: String,
    kind: String,
    config: Json<Value>,
    enabled: bool,
    created_at: i64,
    updated_at: i64,
}

impl From<ChannelRow> for Channel {
    fn from(row: ChannelRow) -> Self {
        Channel {
            id: ChannelId(id_from(row.id)),
            account: AccountId(id_from(row.account_id)),
            name: row.name,
            kind: row.kind,
            config: ChannelConfig::new(row.config.0),
            enabled: row.enabled,
            created_at: time(row.created_at),
            updated_at: time(row.updated_at),
        }
    }
}

fn check_input(channel: &ChannelInput) -> Result<()> {
    check_name(&channel.name)?;
    check_code(&channel.kind, "the channel kind is not valid")
}

pub(super) async fn create(
    pool: &Pool,
    account: AccountId,
    channel: &ChannelInput,
    now: Timestamp,
) -> Result<Channel> {
    check_input(channel)?;
    let row: ChannelRow = sqlx::query_as(concat!(
        "INSERT INTO channels (account_id, name, kind, config, enabled, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $6) RETURNING ",
        columns!()
    ))
    .bind(sql_id(account.get()))
    .bind(&channel.name)
    .bind(&channel.kind)
    .bind(Json(channel.config.expose()))
    .bind(channel.enabled)
    .bind(ms(now))
    .fetch_one(pool)
    .await?;
    Ok(row.into())
}

pub(super) async fn get(pool: &Pool, account: AccountId, id: ChannelId) -> Result<Channel> {
    let row: ChannelRow = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM channels WHERE id = $1 AND account_id = $2"
    ))
    .bind(sql_id(id.get()))
    .bind(sql_id(account.get()))
    .fetch_one(pool)
    .await?;
    Ok(row.into())
}

pub(super) async fn list(pool: &Pool, account: AccountId) -> Result<Vec<Channel>> {
    let rows: Vec<ChannelRow> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM channels WHERE account_id = $1 ORDER BY id"
    ))
    .bind(sql_id(account.get()))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(Channel::from).collect())
}

pub(super) async fn update(
    pool: &Pool,
    account: AccountId,
    id: ChannelId,
    channel: &ChannelInput,
    now: Timestamp,
) -> Result<Channel> {
    check_input(channel)?;
    let row: ChannelRow = sqlx::query_as(concat!(
        "UPDATE channels SET name = $1, kind = $2, config = $3, enabled = $4, updated_at = $5 \
         WHERE id = $6 AND account_id = $7 RETURNING ",
        columns!()
    ))
    .bind(&channel.name)
    .bind(&channel.kind)
    .bind(Json(channel.config.expose()))
    .bind(channel.enabled)
    .bind(ms(now))
    .bind(sql_id(id.get()))
    .bind(sql_id(account.get()))
    .fetch_one(pool)
    .await?;
    Ok(row.into())
}

pub(super) async fn delete(pool: &Pool, account: AccountId, id: ChannelId) -> Result<()> {
    let done = sqlx::query("DELETE FROM channels WHERE id = $1 AND account_id = $2")
        .bind(sql_id(id.get()))
        .bind(sql_id(account.get()))
        .execute(pool)
        .await?;
    one(done.rows_affected())
}

/// Replaces the monitor's channels. The caller has checked the monitor is in
/// the account and runs this in a transaction. Locks the monitor so two
/// concurrent replacements cannot both delete nothing and then both insert.
pub(super) async fn set_for_monitor(
    conn: &mut Conn,
    account: AccountId,
    monitor: MonitorId,
    ids: &[ChannelId],
) -> Result<()> {
    lock_row(&mut *conn, LOCK_MONITOR, sql_id(monitor.get())).await?;
    let ids: BTreeSet<ChannelId> = ids.iter().copied().collect();
    for &id in &ids {
        sqlx::query("SELECT 1 FROM channels WHERE id = $1 AND account_id = $2")
            .bind(sql_id(id.get()))
            .bind(sql_id(account.get()))
            .fetch_one(&mut *conn)
            .await?;
    }
    sqlx::query("DELETE FROM monitor_channels WHERE monitor_id = $1")
        .bind(sql_id(monitor.get()))
        .execute(&mut *conn)
        .await?;
    for id in ids {
        sqlx::query("INSERT INTO monitor_channels (monitor_id, channel_id) VALUES ($1, $2)")
            .bind(sql_id(monitor.get()))
            .bind(sql_id(id.get()))
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Adds one channel to the monitor's, and returns whether it was not among
/// them yet. The caller has checked the monitor is in the account and runs
/// this in a transaction. Locks the monitor as [`set_for_monitor`] does, so
/// that a replacement cannot insert the same link in between.
pub(super) async fn add_to_monitor(
    conn: &mut Conn,
    account: AccountId,
    monitor: MonitorId,
    id: ChannelId,
) -> Result<bool> {
    lock_row(&mut *conn, LOCK_MONITOR, sql_id(monitor.get())).await?;
    sqlx::query("SELECT 1 FROM channels WHERE id = $1 AND account_id = $2")
        .bind(sql_id(id.get()))
        .bind(sql_id(account.get()))
        .fetch_one(&mut *conn)
        .await?;
    let added = sqlx::query(
        "INSERT INTO monitor_channels (monitor_id, channel_id) VALUES ($1, $2) \
         ON CONFLICT (monitor_id, channel_id) DO NOTHING",
    )
    .bind(sql_id(monitor.get()))
    .bind(sql_id(id.get()))
    .execute(&mut *conn)
    .await?;
    Ok(added.rows_affected() > 0)
}

pub(super) async fn for_monitor(
    conn: &mut Conn,
    account: AccountId,
    monitor: MonitorId,
) -> Result<Vec<Channel>> {
    let rows: Vec<ChannelRow> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM channels JOIN monitor_channels ON channel_id = id \
         WHERE monitor_id = $1 AND account_id = $2 ORDER BY id"
    ))
    .bind(sql_id(monitor.get()))
    .bind(sql_id(account.get()))
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().map(Channel::from).collect())
}

pub(super) async fn links(pool: &Pool, account: AccountId) -> Result<Vec<(MonitorId, ChannelId)>> {
    let rows: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT mc.monitor_id, mc.channel_id FROM monitor_channels mc \
         JOIN monitors m ON m.id = mc.monitor_id WHERE m.account_id = $1 \
         ORDER BY mc.monitor_id, mc.channel_id",
    )
    .bind(sql_id(account.get()))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(m, c)| (MonitorId(id_from(m)), ChannelId(id_from(c))))
        .collect())
}

#[derive(FromRow)]
struct DeliveryRow {
    id: i64,
    account_id: i64,
    channel_id: Option<i64>,
    incident_id: Option<i64>,
    channel_kind: String,
    event: String,
    at: i64,
    ok: bool,
    error_code: Option<String>,
    delivery_key: Option<String>,
    outbox_id: Option<i64>,
    lease_epoch: Option<i64>,
    subscriber_id: Option<i64>,
}

impl TryFrom<DeliveryRow> for Delivery {
    type Error = StorageError;

    fn try_from(row: DeliveryRow) -> Result<Self> {
        let key = match row.delivery_key {
            Some(text) => Some(DeliveryKey::parse(&text).ok_or_else(|| {
                StorageError::corrupt(std::io::Error::other("a delivery key is not 32 hex digits"))
            })?),
            None => None,
        };
        let lease_epoch = row
            .lease_epoch
            .map(|epoch| {
                u64::try_from(epoch).map_err(|_| {
                    StorageError::corrupt(std::io::Error::other("a delivery's epoch is negative"))
                })
            })
            .transpose()?;
        Ok(Delivery {
            id: DeliveryId(id_from(row.id)),
            account: AccountId(id_from(row.account_id)),
            channel: row.channel_id.map(|id| ChannelId(id_from(id))),
            incident: row.incident_id.map(|id| IncidentId(id_from(id))),
            channel_kind: row.channel_kind,
            event: row.event,
            at: time(row.at),
            ok: row.ok,
            error_code: row.error_code,
            key,
            outbox: row.outbox_id.map(|id| OutboxId(id_from(id))),
            lease_epoch,
            subscriber: row.subscriber_id.map(|id| SubscriberId(id_from(id))),
        })
    }
}

macro_rules! delivery_columns {
    () => {
        "id, account_id, channel_id, incident_id, channel_kind, event, at, ok, error_code, \
         delivery_key, outbox_id, lease_epoch, subscriber_id"
    };
}

/// Logs a delivery after checking its channel, incident and outbox row are
/// in its account. Runs in a transaction. A delivery whose key is already logged
/// stores nothing and returns the logged entry, even if its channel or
/// incident was deleted since.
pub(super) async fn record_delivery(conn: &mut Conn, delivery: &NewDelivery) -> Result<Delivery> {
    check_code(&delivery.channel_kind, "the channel kind is not valid")?;
    check_code(&delivery.event, "the event is not valid")?;
    if let Some(code) = &delivery.error_code {
        check_code(code, "the error code is not valid")?;
    }
    let lease_epoch = sql_epoch(delivery.lease_epoch)?;
    if let Some(key) = delivery.key
        && let Some(logged) = by_key(&mut *conn, key).await?
    {
        return same_delivery(logged, delivery);
    }
    let account = sql_id(delivery.account.get());
    if let Err(error) = check_links(&mut *conn, delivery).await {
        // A Postgres retry can miss the first write while that still
        // commits, and then find its channel or incident deleted. Look
        // again: the first write may have landed meanwhile.
        if let (StorageError::NotFound, Some(key)) = (&error, delivery.key)
            && let Some(logged) = by_key(&mut *conn, key).await?
        {
            return same_delivery(logged, delivery);
        }
        return Err(error);
    }
    // Two writes of one key racing past the lookup: the second stores
    // nothing and reads the first's entry below.
    let row: Option<DeliveryRow> = sqlx::query_as(concat!(
        "INSERT INTO deliveries \
         (account_id, channel_id, incident_id, channel_kind, event, at, ok, error_code, \
         delivery_key, outbox_id, lease_epoch, subscriber_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
         ON CONFLICT (delivery_key) WHERE delivery_key IS NOT NULL DO NOTHING RETURNING ",
        delivery_columns!()
    ))
    .bind(account)
    .bind(delivery.channel.map(|id| sql_id(id.get())))
    .bind(delivery.incident.map(|id| sql_id(id.get())))
    .bind(&delivery.channel_kind)
    .bind(&delivery.event)
    .bind(ms(delivery.at))
    .bind(delivery.ok)
    .bind(delivery.error_code.as_deref())
    .bind(delivery.key.map(|key| key.to_string()))
    .bind(delivery.outbox.map(|id| sql_id(id.get())))
    .bind(lease_epoch)
    .bind(delivery.subscriber.map(|id| sql_id(id.get())))
    .fetch_optional(&mut *conn)
    .await?;
    match (row, delivery.key) {
        (Some(row), _) => row.try_into(),
        (None, Some(key)) => {
            let logged = by_key(conn, key).await?.ok_or(StorageError::NotFound)?;
            same_delivery(logged, delivery)
        }
        // Without a key nothing can conflict, so the insert returns a row.
        (None, None) => Err(StorageError::corrupt(std::io::Error::other(
            "logging a delivery returned no entry",
        ))),
    }
}

/// `NotFound` unless the delivery's channel, incident and outbox row are in
/// its account.
async fn check_links(conn: &mut Conn, delivery: &NewDelivery) -> Result<()> {
    let account = sql_id(delivery.account.get());
    if let Some(channel) = delivery.channel {
        sqlx::query("SELECT 1 FROM channels WHERE id = $1 AND account_id = $2")
            .bind(sql_id(channel.get()))
            .bind(account)
            .fetch_one(&mut *conn)
            .await?;
    }
    if let Some(incident) = delivery.incident {
        sqlx::query(
            "SELECT 1 FROM incidents i JOIN monitors m ON m.id = i.monitor_id              WHERE i.id = $1 AND m.account_id = $2",
        )
        .bind(sql_id(incident.get()))
        .bind(account)
        .fetch_one(&mut *conn)
        .await?;
    }
    if let Some(outbox) = delivery.outbox {
        sqlx::query("SELECT 1 FROM alert_outbox WHERE id = $1 AND account_id = $2")
            .bind(sql_id(outbox.get()))
            .bind(account)
            .fetch_one(conn)
            .await?;
    }
    Ok(())
}

async fn by_key(conn: &mut Conn, key: DeliveryKey) -> Result<Option<Delivery>> {
    let row: Option<DeliveryRow> = sqlx::query_as(concat!(
        "SELECT ",
        delivery_columns!(),
        " FROM deliveries WHERE delivery_key = $1"
    ))
    .bind(key.to_string())
    .fetch_optional(conn)
    .await?;
    row.map(Delivery::try_from).transpose()
}

/// The entry logged under `delivery`'s key, if it records the same
/// delivery. Keys are random, so another delivery under the same key means
/// a sender reused one: `Conflict`. A logged channel, incident or outbox row
/// must match; one the log no longer has may have been deleted or pruned,
/// which clears it there, so it matches any.
fn same_delivery(logged: Delivery, delivery: &NewDelivery) -> Result<Delivery> {
    let same = logged.account == delivery.account
        && logged.channel.is_none_or(|id| delivery.channel == Some(id))
        && logged
            .incident
            .is_none_or(|id| delivery.incident == Some(id))
        && logged.channel_kind == delivery.channel_kind
        && logged.event == delivery.event
        && logged.at == delivery.at
        && logged.ok == delivery.ok
        && logged.error_code == delivery.error_code
        && logged.outbox.is_none_or(|id| delivery.outbox == Some(id))
        && logged.lease_epoch == delivery.lease_epoch
        && logged.subscriber == delivery.subscriber;
    if same {
        Ok(logged)
    } else {
        Err(StorageError::Conflict(ConflictKind::Other))
    }
}

pub(super) async fn deliveries(
    pool: &Pool,
    account: AccountId,
    page: Page,
) -> Result<Vec<Delivery>> {
    let (limit, offset) = page.sql();
    let rows: Vec<DeliveryRow> = sqlx::query_as(concat!(
        "SELECT ",
        delivery_columns!(),
        " FROM deliveries WHERE account_id = $1 ORDER BY at DESC, id DESC LIMIT $2 OFFSET $3"
    ))
    .bind(sql_id(account.get()))
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(Delivery::try_from).collect()
}

/// Successful deliveries in the UTC calendar month containing `at`. Failed
/// attempts sent nothing, so they do not use up the allowance.
pub(super) async fn count_monthly(
    pool: &Pool,
    account: AccountId,
    channel_kind: &str,
    at: Timestamp,
) -> Result<u32> {
    let (start, end) = month_bounds(at);
    let (n,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM deliveries WHERE account_id = $1 AND channel_kind = $2 \
         AND ok = TRUE AND at >= $3 AND at < $4",
    )
    .bind(sql_id(account.get()))
    .bind(channel_kind)
    .bind(ms(start))
    .bind(ms(end))
    .fetch_one(pool)
    .await?;
    u32::try_from(count(n)).map_err(|_| StorageError::bad_value("delivery count"))
}

pub(super) async fn prune_deliveries(pool: &Pool, before: Timestamp) -> Result<u64> {
    let done = sqlx::query("DELETE FROM deliveries WHERE at < $1")
        .bind(ms(before))
        .execute(pool)
        .await?;
    Ok(done.rows_affected())
}
