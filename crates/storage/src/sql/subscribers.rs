//! Status-page email subscribers and server secrets.

use std::time::Duration;

use sqlx::FromRow;
use uptimefish_core::{MonitorId, Timestamp};

use super::{Conn, Pool, id_from, ms, one, sql_id, time};
use crate::account::email_key;
use crate::error::{Result, StorageError};
use crate::id::{AccountId, MaintenanceId, StatusPageId, SubscriberId};
use crate::{ClaimClock, Page, Subscriber, SubscriberTarget, Subscription};

/// Longest nonce accepted.
const MAX_NONCE_BYTES: usize = 64;
/// Longest secret name and value.
const MAX_SECRET_NAME_BYTES: usize = 100;
const MAX_SECRET_BYTES: usize = 1024;

macro_rules! columns {
    () => {
        "s.id, s.page_id, p.account_id, s.email, s.token_nonce, s.created_at, \
         s.confirmation_sent_at, s.confirmed_at"
    };
}

#[derive(FromRow)]
struct SubscriberRow {
    id: i64,
    page_id: i64,
    account_id: i64,
    email: String,
    token_nonce: Vec<u8>,
    created_at: i64,
    confirmation_sent_at: Option<i64>,
    confirmed_at: Option<i64>,
}

impl From<SubscriberRow> for Subscriber {
    fn from(row: SubscriberRow) -> Self {
        Subscriber {
            id: SubscriberId(id_from(row.id)),
            page: StatusPageId(id_from(row.page_id)),
            account: AccountId(id_from(row.account_id)),
            email: row.email,
            token_nonce: row.token_nonce,
            created_at: time(row.created_at),
            confirmation_sent_at: row.confirmation_sent_at.map(time),
            confirmed_at: row.confirmed_at.map(time),
        }
    }
}

#[derive(FromRow)]
struct TargetRow {
    #[sqlx(flatten)]
    subscriber: SubscriberRow,
    title: String,
    slug: String,
    custom_hostname: Option<String>,
    monitor_name: Option<String>,
}

impl From<TargetRow> for SubscriberTarget {
    fn from(row: TargetRow) -> Self {
        SubscriberTarget {
            subscriber: row.subscriber.into(),
            page_title: row.title,
            page_slug: row.slug,
            page_hostname: row.custom_hostname,
            monitor_name: row.monitor_name,
        }
    }
}

async fn by_id(conn: &mut Conn, id: i64) -> Result<Option<Subscriber>> {
    let row: Option<SubscriberRow> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM status_page_subscribers s JOIN status_pages p ON p.id = s.page_id WHERE s.id = $1"
    ))
    .bind(id)
    .fetch_optional(conn)
    .await?;
    Ok(row.map(Subscriber::from))
}

/// Run in a transaction. The caller has checked the page is in the account.
pub(super) async fn subscribe(
    conn: &mut Conn,
    page: StatusPageId,
    email: &str,
    nonce: &[u8],
    now: Timestamp,
) -> Result<Subscription> {
    let email = email.trim();
    let key = email_key(email)?;
    if nonce.is_empty() || nonce.len() > MAX_NONCE_BYTES {
        return Err(StorageError::Invalid("the nonce must be 1-64 bytes"));
    }
    // Concurrent subscriptions of one address both insert; one wins and the
    // other reads the winner's row.
    let inserted: Option<(i64,)> = sqlx::query_as(
        "INSERT INTO status_page_subscribers (page_id, email, email_key, token_nonce, created_at) \
         VALUES ($1, $2, $3, $4, $5) ON CONFLICT (page_id, email_key) DO NOTHING RETURNING id",
    )
    .bind(sql_id(page.get()))
    .bind(email)
    .bind(&key)
    .bind(nonce)
    .bind(ms(now))
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((id,)) = inserted {
        let subscriber = by_id(conn, id).await?.ok_or(StorageError::NotFound)?;
        return Ok(Subscription::Created(subscriber));
    }
    let (id,): (i64,) = sqlx::query_as(
        "SELECT id FROM status_page_subscribers WHERE page_id = $1 AND email_key = $2",
    )
    .bind(sql_id(page.get()))
    .bind(&key)
    .fetch_one(&mut *conn)
    .await?;
    let subscriber = by_id(conn, id).await?.ok_or(StorageError::NotFound)?;
    Ok(if subscriber.is_confirmed() {
        Subscription::Confirmed(subscriber)
    } else {
        Subscription::Pending(subscriber)
    })
}

/// Run in a write transaction holding the subscriber's row. One statement,
/// so concurrent claims cannot both see the old time, and the time is read
/// once, for both the comparison and the stored value.
pub(super) async fn claim_confirmation(
    conn: &mut Conn,
    id: SubscriberId,
    clock: ClaimClock,
    cooldown: Duration,
) -> Result<Option<Timestamp>> {
    // The time is read once, in `c`, for both the comparison and the
    // stored value.
    const CLAIM: &str = concat!(
        "UPDATE status_page_subscribers SET confirmation_sent_at = c.at \
         FROM (SELECT COALESCE($2, ",
        clock_ms!(),
        ") AS at) AS c \
         WHERE status_page_subscribers.id = $1 AND confirmed_at IS NULL \
         AND (confirmation_sent_at IS NULL OR confirmation_sent_at <= c.at - $3) \
         RETURNING confirmation_sent_at"
    );
    let cooldown = i64::try_from(cooldown.as_millis()).unwrap_or(i64::MAX);
    let at: Option<i64> = sqlx::query_scalar(CLAIM)
        .bind(sql_id(id.get()))
        .bind(clock.fixed_ms())
        .bind(cooldown)
        .fetch_optional(conn)
        .await?;
    Ok(at.map(time))
}

pub(super) async fn unclaim_confirmation(
    pool: &Pool,
    id: SubscriberId,
    claimed_at: Timestamp,
    previous: Option<Timestamp>,
) -> Result<()> {
    sqlx::query(
        "UPDATE status_page_subscribers SET confirmation_sent_at = $1 \
         WHERE id = $2 AND confirmation_sent_at = $3",
    )
    .bind(previous.map(ms))
    .bind(sql_id(id.get()))
    .bind(ms(claimed_at))
    .execute(pool)
    .await?;
    Ok(())
}

pub(super) async fn get(conn: &mut Conn, id: SubscriberId) -> Result<Option<Subscriber>> {
    by_id(conn, sql_id(id.get())).await
}

/// Run in a transaction.
pub(super) async fn confirm(
    conn: &mut Conn,
    id: SubscriberId,
    at: Timestamp,
) -> Result<Subscriber> {
    let done = sqlx::query(
        "UPDATE status_page_subscribers SET confirmed_at = $1 WHERE id = $2 AND confirmed_at IS NULL",
    )
    .bind(ms(at))
    .bind(sql_id(id.get()))
    .execute(&mut *conn)
    .await?;
    let _ = done;
    by_id(conn, sql_id(id.get()))
        .await?
        .ok_or(StorageError::NotFound)
}

pub(super) async fn delete(pool: &Pool, id: SubscriberId) -> Result<bool> {
    let done = sqlx::query("DELETE FROM status_page_subscribers WHERE id = $1")
        .bind(sql_id(id.get()))
        .execute(pool)
        .await?;
    Ok(done.rows_affected() > 0)
}

/// Confirmed subscribers of all the account's pages.
pub(super) async fn count(pool: &Pool, account: AccountId) -> Result<u32> {
    let (n,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM status_page_subscribers s JOIN status_pages p ON p.id = s.page_id \
         WHERE p.account_id = $1 AND s.confirmed_at IS NOT NULL",
    )
    .bind(sql_id(account.get()))
    .fetch_one(pool)
    .await?;
    Ok(u32::try_from(n).unwrap_or(u32::MAX))
}

/// The caller has checked the page is in the account.
pub(super) async fn for_page(
    conn: &mut Conn,
    page: StatusPageId,
    paging: Page,
) -> Result<Vec<Subscriber>> {
    let (limit, offset) = paging.sql();
    let rows: Vec<SubscriberRow> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM status_page_subscribers s JOIN status_pages p ON p.id = s.page_id \
         WHERE s.page_id = $1 ORDER BY s.created_at DESC, s.id DESC LIMIT $2 OFFSET $3"
    ))
    .bind(sql_id(page.get()))
    .bind(limit)
    .bind(offset)
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().map(Subscriber::from).collect())
}

pub(super) async fn remove(
    pool: &Pool,
    account: AccountId,
    page: StatusPageId,
    id: SubscriberId,
) -> Result<()> {
    let done = sqlx::query(
        "DELETE FROM status_page_subscribers WHERE id = $1 AND page_id = $2 AND page_id IN \
         (SELECT id FROM status_pages WHERE account_id = $3)",
    )
    .bind(sql_id(id.get()))
    .bind(sql_id(page.get()))
    .bind(sql_id(account.get()))
    .execute(pool)
    .await?;
    one(done.rows_affected())
}

/// Who to email when `monitor` goes down or recovers.
pub(super) async fn for_monitor(pool: &Pool, monitor: MonitorId) -> Result<Vec<SubscriberTarget>> {
    let rows: Vec<TargetRow> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        ", p.title, p.slug, p.custom_hostname, \
         COALESCE(spm.display_name, m.name) AS monitor_name \
         FROM status_page_monitors spm \
         JOIN status_pages p ON p.id = spm.page_id \
         JOIN monitors m ON m.id = spm.monitor_id \
         JOIN status_page_subscribers s ON s.page_id = p.id \
         WHERE spm.monitor_id = $1 AND p.published = TRUE AND p.subscriptions_enabled = TRUE \
         AND s.confirmed_at IS NOT NULL ORDER BY s.id"
    ))
    .bind(sql_id(monitor.get()))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(SubscriberTarget::from).collect())
}

/// Who to email when maintenance window `id` starts: subscribers of pages
/// that list a monitor it covers, once per page.
pub(super) async fn for_maintenance(
    pool: &Pool,
    id: MaintenanceId,
) -> Result<Vec<SubscriberTarget>> {
    let rows: Vec<TargetRow> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        ", p.title, p.slug, p.custom_hostname, CAST(NULL AS TEXT) AS monitor_name \
         FROM status_pages p \
         JOIN status_page_subscribers s ON s.page_id = p.id \
         JOIN maintenance_windows w ON w.id = $1 AND w.account_id = p.account_id \
         WHERE p.published = TRUE AND p.subscriptions_enabled = TRUE \
         AND s.confirmed_at IS NOT NULL AND EXISTS (\
         SELECT 1 FROM maintenance_monitors mm JOIN status_page_monitors spm \
         ON spm.monitor_id = mm.monitor_id WHERE mm.window_id = w.id AND spm.page_id = p.id) \
         ORDER BY s.id"
    ))
    .bind(sql_id(id.get()))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(SubscriberTarget::from).collect())
}

pub(super) async fn prune_unconfirmed(pool: &Pool, before: Timestamp) -> Result<u64> {
    let done = sqlx::query(
        "DELETE FROM status_page_subscribers WHERE confirmed_at IS NULL \
         AND COALESCE(confirmation_sent_at, created_at) < $1",
    )
    .bind(ms(before))
    .execute(pool)
    .await?;
    Ok(done.rows_affected())
}

pub(super) async fn server_secret(pool: &Pool, name: &str, candidate: &[u8]) -> Result<Vec<u8>> {
    if name.is_empty() || name.len() > MAX_SECRET_NAME_BYTES {
        return Err(StorageError::Invalid("the secret name must be 1-100 bytes"));
    }
    if candidate.is_empty() || candidate.len() > MAX_SECRET_BYTES {
        return Err(StorageError::Invalid("the secret must be 1-1024 bytes"));
    }
    sqlx::query(
        "INSERT INTO server_secrets (name, value) VALUES ($1, $2) ON CONFLICT (name) DO NOTHING",
    )
    .bind(name)
    .bind(candidate)
    .execute(pool)
    .await?;
    let (value,): (Vec<u8>,) = sqlx::query_as("SELECT value FROM server_secrets WHERE name = $1")
        .bind(name)
        .fetch_one(pool)
        .await?;
    Ok(value)
}
