//! The alert outbox (see [`crate::outbox`]).

use std::collections::BTreeSet;
use std::time::Duration;

use sqlx::FromRow;
use sqlx::types::Json;
use uptimefish_core::{Failure, MonitorId, Timestamp};

use super::{Conn, Pool, id_from, ms, sql_id, time};
use crate::error::{ConflictKind, Result, StorageError};
use crate::id::{AccountId, ChannelId, IncidentId, OutboxId, SubscriberId};
use crate::outbox::{
    ClaimToken, ExpiredAlert, NewOutbox, OUTBOX_REPLAY_WINDOW, OutboxClaim, OutboxEntry,
    OutboxEvent, OutboxProgress, OutboxPruned, SenderId, sql_epoch,
};
use crate::{IncidentRecord, Page};

macro_rules! columns {
    () => {
        "id, account_id, monitor_id, incident_id, event, monitor_name, monitor_target, \
         started_at, resolved_at, cause, created_at, raised_epoch, owner, owner_epoch, \
         claim_token, claimed_at, claims, sent_at, expired_at"
    };
}

#[derive(FromRow)]
struct OutboxRow {
    id: i64,
    account_id: i64,
    monitor_id: i64,
    incident_id: Option<i64>,
    event: String,
    monitor_name: String,
    monitor_target: String,
    started_at: i64,
    resolved_at: Option<i64>,
    cause: Option<Json<Failure>>,
    created_at: i64,
    raised_epoch: Option<i64>,
    owner: String,
    owner_epoch: Option<i64>,
    claim_token: String,
    claimed_at: i64,
    claims: i32,
    sent_at: Option<i64>,
    expired_at: Option<i64>,
}

fn corrupt(what: &'static str) -> StorageError {
    StorageError::corrupt(std::io::Error::other(what))
}

/// An epoch read back. Stored epochs were checked on the way in.
fn epoch_from(value: Option<i64>) -> Result<Option<u64>> {
    value
        .map(|epoch| u64::try_from(epoch).map_err(|_| corrupt("an outbox epoch is negative")))
        .transpose()
}

impl TryFrom<OutboxRow> for OutboxEntry {
    type Error = StorageError;

    fn try_from(row: OutboxRow) -> Result<Self> {
        let event = match (row.event.as_str(), row.cause, row.resolved_at) {
            ("down", Some(cause), None) => OutboxEvent::Down { cause: cause.0 },
            ("recovered", None, Some(at)) => OutboxEvent::Recovered {
                resolved_at: time(at),
            },
            _ => return Err(corrupt("an outbox row's event does not match its fields")),
        };
        Ok(OutboxEntry {
            id: OutboxId(id_from(row.id)),
            account: AccountId(id_from(row.account_id)),
            monitor: MonitorId(id_from(row.monitor_id)),
            incident: row.incident_id.map(|id| IncidentId(id_from(id))),
            event,
            monitor_name: row.monitor_name,
            monitor_target: row.monitor_target,
            started_at: time(row.started_at),
            created_at: time(row.created_at),
            raised_epoch: epoch_from(row.raised_epoch)?,
            owner: SenderId::new(row.owner).map_err(|_| corrupt("an outbox owner is not valid"))?,
            owner_epoch: epoch_from(row.owner_epoch)?,
            claim: ClaimToken::new(row.claim_token)
                .map_err(|_| corrupt("an outbox claim token is not valid"))?,
            claimed_at: time(row.claimed_at),
            claims: u32::try_from(row.claims).map_err(|_| corrupt("an outbox claim count"))?,
            sent_at: row.sent_at.map(time),
            expired_at: row.expired_at.map(time),
        })
    }
}

/// Writes the row a transition owes, in the transition's transaction, and
/// returns its id. The account is the monitor's.
async fn insert(
    conn: &mut Conn,
    monitor: MonitorId,
    incident: Option<IncidentId>,
    event: OutboxEvent,
    started_at: Timestamp,
    draft: &NewOutbox,
) -> Result<OutboxId> {
    let epoch = sql_epoch(draft.raised_epoch)?;
    let (cause, resolved_at) = match event {
        OutboxEvent::Down { cause } => (Some(Json(cause)), None),
        OutboxEvent::Recovered { resolved_at } => (None, Some(ms(resolved_at))),
    };
    let (id,): (i64,) = sqlx::query_as(
        "INSERT INTO alert_outbox (account_id, monitor_id, incident_id, event, monitor_name, \
         monitor_target, started_at, resolved_at, cause, created_at, raised_epoch, owner, \
         owner_epoch, claim_token, claimed_at) \
         SELECT account_id, id, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $10, $12, $9 \
         FROM monitors WHERE id = $1 RETURNING id",
    )
    .bind(sql_id(monitor.get()))
    .bind(incident.map(|id| sql_id(id.get())))
    .bind(event.name())
    .bind(&draft.monitor_name)
    .bind(&draft.monitor_target)
    .bind(ms(started_at))
    .bind(resolved_at)
    .bind(cause)
    .bind(ms(draft.created_at))
    .bind(epoch)
    .bind(draft.owner.as_str())
    .bind(draft.claim.as_str())
    .fetch_optional(conn)
    .await?
    .ok_or(StorageError::NotFound)?;
    Ok(OutboxId(id_from(id)))
}

/// The row for an incident just opened: a down alert with its cause and
/// start.
pub(super) async fn insert_opened(
    conn: &mut Conn,
    opened: &IncidentRecord,
    draft: &NewOutbox,
) -> Result<OutboxId> {
    let incident = &opened.incident;
    insert(
        conn,
        incident.monitor,
        Some(opened.id),
        OutboxEvent::Down {
            cause: incident.cause,
        },
        incident.started_at,
        draft,
    )
    .await
}

/// The row for the recovery at `at` that resolved `resolved`: it starts
/// when the incident did.
pub(super) async fn insert_resolved(
    conn: &mut Conn,
    monitor: MonitorId,
    at: Timestamp,
    resolved: &IncidentRecord,
    draft: &NewOutbox,
) -> Result<OutboxId> {
    insert(
        conn,
        monitor,
        Some(resolved.id),
        OutboxEvent::Recovered { resolved_at: at },
        resolved.incident.started_at,
        draft,
    )
    .await
}

/// An expired row as a claim reports it.
fn expired_alert(id: i64, monitor: i64, event: &str, created_at: i64) -> Result<ExpiredAlert> {
    let event = match event {
        "down" => "down",
        "recovered" => "recovered",
        _ => return Err(corrupt("an outbox row's event is not known")),
    };
    Ok(ExpiredAlert {
        id: OutboxId(id_from(id)),
        monitor: MonitorId(id_from(monitor)),
        event,
        created_at: time(created_at),
    })
}

/// One claim, in a transaction: marks rows other processes left unsent
/// past the window expired, then takes over up to `limit` rows that are
/// due, oldest first, all under `token`. With `idle`, a row is due only if
/// its claim time, which its write, each claim and each fence set, is more
/// than `idle` before `now`. On Postgres, rows another
/// transaction holds, such as a concurrent claim's or a fence's, are
/// skipped rather than waited for, so concurrent claims take disjoint sets
/// and never deadlock; `more_pending` then tells the caller to come back.
///
/// Every claim records its token with the owner and epoch that made it.
/// If `token` is already recorded under the same owner and epoch, an
/// earlier call with it committed, and its outcome was lost on the way
/// back: the rows it still holds are returned again and nothing changes.
/// A token recorded under another owner or epoch, or still held by an
/// engine's rows, is refused, so a reused token never hands one claim's
/// rows to another caller, nor gives two holds one token.
pub(super) async fn claim(
    conn: &mut Conn,
    owner: &SenderId,
    epoch: Option<u64>,
    token: &ClaimToken,
    now: Timestamp,
    idle: Option<Duration>,
    limit: u32,
) -> Result<OutboxClaim> {
    let epoch = sql_epoch(epoch)?;
    let before = |span: Duration| {
        ms(now).saturating_sub(i64::try_from(span.as_millis()).unwrap_or(i64::MAX))
    };
    let cutoff = before(OUTBOX_REPLAY_WINDOW);
    let idle_before = idle.map(before);

    let (claimed, expired) = match made_by(conn, token).await? {
        Some(made) => replay_own(conn, owner, epoch, token, made).await?,
        None => {
            // An engine's token, which no claim records (see
            // `NewOutbox::claim`).
            let engines: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM alert_outbox \
                 WHERE claim_token = $1 AND sent_at IS NULL)",
            )
            .bind(token.as_str())
            .fetch_one(&mut *conn)
            .await?;
            if engines {
                return Err(token_taken());
            }
            // Nothing when a concurrent claim recorded the token first.
            let recorded: Option<String> = sqlx::query_scalar(
                "INSERT INTO alert_outbox_claims (token, owner, owner_epoch, claimed_at) \
                 VALUES ($1, $2, $3, $4) ON CONFLICT (token) DO NOTHING RETURNING token",
            )
            .bind(token.as_str())
            .bind(owner.as_str())
            .bind(epoch)
            .bind(ms(now))
            .fetch_optional(&mut *conn)
            .await?;
            if recorded.is_some() {
                take(conn, owner, epoch, token, now, cutoff, idle_before, limit).await?
            } else {
                // Another attempt recorded the token after the lookup above.
                // On Postgres the insert waited for it to commit, so its
                // record and rows can be read now: a retry of the same
                // claim that overlapped the first gets its page back.
                let made = made_by(conn, token).await?.ok_or_else(token_taken)?;
                replay_own(conn, owner, epoch, token, made).await?
            }
        }
    };

    // Without locks, so rows held elsewhere count too. What this claim
    // took is the caller's now, so not counted.
    let more_pending: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM alert_outbox \
         WHERE sent_at IS NULL AND expired_at IS NULL AND owner <> $1 \
         AND (created_at < $3 OR (($2 IS NULL OR owner_epoch IS NULL OR owner_epoch < $2) \
         AND ($4 IS NULL OR claimed_at < $4))))",
    )
    .bind(owner.as_str())
    .bind(epoch)
    .bind(cutoff)
    .bind(idle_before)
    .fetch_one(&mut *conn)
    .await?;
    Ok(OutboxClaim {
        claimed,
        expired,
        more_pending,
    })
}

/// A claim token another claim, process, epoch or engine holds.
fn token_taken() -> StorageError {
    StorageError::Conflict(ConflictKind::ClaimToken)
}

/// The process and epoch whose claim recorded `token`, if one did.
async fn made_by(conn: &mut Conn, token: &ClaimToken) -> Result<Option<(String, Option<i64>)>> {
    Ok(
        sqlx::query_as("SELECT owner, owner_epoch FROM alert_outbox_claims WHERE token = $1")
            .bind(token.as_str())
            .fetch_optional(&mut *conn)
            .await?,
    )
}

/// The replay of the claim `token`, recorded as made by `made`, if that is
/// `owner` under `epoch`; refused otherwise. Writes nothing.
async fn replay_own(
    conn: &mut Conn,
    owner: &SenderId,
    epoch: Option<i64>,
    token: &ClaimToken,
    (made_owner, made_epoch): (String, Option<i64>),
) -> Result<(Vec<OutboxEntry>, Vec<ExpiredAlert>)> {
    if made_owner != owner.as_str() || made_epoch != epoch {
        return Err(token_taken());
    }
    replay(conn, owner, token).await
}

/// What the claim `token`, recorded as `owner`'s, still holds: the unsent
/// rows it took, and those it expired.
async fn replay(
    conn: &mut Conn,
    owner: &SenderId,
    token: &ClaimToken,
) -> Result<(Vec<OutboxEntry>, Vec<ExpiredAlert>)> {
    let held: Vec<OutboxRow> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM alert_outbox WHERE claim_token = $1 AND sent_at IS NULL ORDER BY id"
    ))
    .bind(token.as_str())
    .fetch_all(&mut *conn)
    .await?;
    let mut claimed = Vec::new();
    let mut expired = Vec::new();
    for row in held {
        if row.expired_at.is_some() {
            expired.push(expired_alert(
                row.id,
                row.monitor_id,
                &row.event,
                row.created_at,
            )?);
        } else if row.owner == owner.as_str() {
            claimed.push(OutboxEntry::try_from(row)?);
        }
    }
    Ok((claimed, expired))
}

/// The writes of a claim not made before: the expiry, then the takeover,
/// of rows whose claim time is before `idle_before`, if given.
#[allow(clippy::too_many_arguments)]
async fn take(
    conn: &mut Conn,
    owner: &SenderId,
    epoch: Option<i64>,
    token: &ClaimToken,
    now: Timestamp,
    cutoff: i64,
    idle_before: Option<i64>,
    limit: u32,
) -> Result<(Vec<OutboxEntry>, Vec<ExpiredAlert>)> {
    // The expiring claim's token replaces the holder's, so the holder's
    // next fence fails and it never marks the row sent, and a retry of this
    // claim finds what it expired.
    let expired: Vec<(i64, i64, String, i64)> = sqlx::query_as(concat!(
        "WITH old AS (SELECT id AS old_id FROM alert_outbox \
         WHERE sent_at IS NULL AND expired_at IS NULL AND created_at < $2 AND owner <> $3 \
         ORDER BY id",
        skip_locked!(),
        ") UPDATE alert_outbox SET expired_at = $1, claim_token = $4 \
         FROM old WHERE alert_outbox.id = old.old_id \
         RETURNING id, monitor_id, event, created_at"
    ))
    .bind(ms(now))
    .bind(cutoff)
    .bind(owner.as_str())
    .bind(token.as_str())
    .fetch_all(&mut *conn)
    .await?;
    let mut expired = expired
        .into_iter()
        .map(|(id, monitor, event, created_at)| expired_alert(id, monitor, &event, created_at))
        .collect::<Result<Vec<_>>>()?;
    expired.sort_by_key(|alert| alert.id);

    // A row whose owner runs under a higher epoch is left to it. A NULL
    // epoch on either side may take a row: an engine without a lease can
    // still recover what a stopped one left, as dual sending around a
    // witness outage is accepted.
    let rows: Vec<OutboxRow> = sqlx::query_as(concat!(
        "WITH due AS (SELECT id AS due_id FROM alert_outbox \
         WHERE sent_at IS NULL AND expired_at IS NULL AND created_at >= $4 AND owner <> $1 \
         AND ($2 IS NULL OR owner_epoch IS NULL OR owner_epoch < $2) \
         AND ($7 IS NULL OR claimed_at < $7) \
         ORDER BY id LIMIT $5",
        skip_locked!(),
        ") UPDATE alert_outbox SET owner = $1, owner_epoch = $2, claim_token = $6, \
         claimed_at = $3, claims = claims + 1 FROM due WHERE alert_outbox.id = due.due_id \
         RETURNING ",
        columns!()
    ))
    .bind(owner.as_str())
    .bind(epoch)
    .bind(ms(now))
    .bind(cutoff)
    .bind(i64::from(limit))
    .bind(token.as_str())
    .bind(idle_before)
    .fetch_all(&mut *conn)
    .await?;
    let mut claimed = rows
        .into_iter()
        .map(OutboxEntry::try_from)
        .collect::<Result<Vec<_>>>()?;
    claimed.sort_by_key(|entry| entry.id);
    Ok((claimed, expired))
}

/// Refreshes the claim time if the unsent, unexpired row is still held
/// under `token` by `owner`. `false` if it is not: a later claim took it,
/// it was sent or expired, or it is gone.
pub(super) async fn fence(
    pool: &Pool,
    id: OutboxId,
    owner: &SenderId,
    token: &ClaimToken,
    now: Timestamp,
) -> Result<bool> {
    let done = sqlx::query(
        "UPDATE alert_outbox SET claimed_at = $4 \
         WHERE id = $1 AND owner = $2 AND claim_token = $3 \
         AND sent_at IS NULL AND expired_at IS NULL",
    )
    .bind(sql_id(id.get()))
    .bind(owner.as_str())
    .bind(token.as_str())
    .bind(ms(now))
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Marks the row sent if it passes the fence.
pub(super) async fn sent(
    pool: &Pool,
    id: OutboxId,
    owner: &SenderId,
    token: &ClaimToken,
    now: Timestamp,
) -> Result<bool> {
    let done = sqlx::query(
        "UPDATE alert_outbox SET sent_at = $4 \
         WHERE id = $1 AND owner = $2 AND claim_token = $3 \
         AND sent_at IS NULL AND expired_at IS NULL",
    )
    .bind(sql_id(id.get()))
    .bind(owner.as_str())
    .bind(token.as_str())
    .bind(ms(now))
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

pub(super) async fn progress(pool: &Pool, id: OutboxId) -> Result<OutboxProgress> {
    let rows: Vec<(Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT channel_id, subscriber_id FROM deliveries WHERE outbox_id = $1 AND ok = TRUE",
    )
    .bind(sql_id(id.get()))
    .fetch_all(pool)
    .await?;
    let mut progress = OutboxProgress {
        channels: BTreeSet::new(),
        subscribers: BTreeSet::new(),
    };
    for (channel, subscriber) in rows {
        if let Some(channel) = channel {
            progress.channels.insert(ChannelId(id_from(channel)));
        }
        if let Some(subscriber) = subscriber {
            progress
                .subscribers
                .insert(SubscriberId(id_from(subscriber)));
        }
    }
    Ok(progress)
}

pub(super) async fn for_monitor(
    pool: &Pool,
    monitor: MonitorId,
    page: Page,
) -> Result<Vec<OutboxEntry>> {
    let (limit, offset) = page.sql();
    let rows: Vec<OutboxRow> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM alert_outbox WHERE monitor_id = $1 ORDER BY id DESC LIMIT $2 OFFSET $3"
    ))
    .bind(sql_id(monitor.get()))
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(OutboxEntry::try_from).collect()
}

/// Deletes rows created before `before`, in a transaction, counting those
/// never sent. The delivery log's links to them are cleared by the foreign
/// key.
pub(super) async fn prune(conn: &mut Conn, before: Timestamp) -> Result<OutboxPruned> {
    let (unsent,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM alert_outbox WHERE created_at < $1 AND sent_at IS NULL",
    )
    .bind(ms(before))
    .fetch_one(&mut *conn)
    .await?;
    let done = sqlx::query("DELETE FROM alert_outbox WHERE created_at < $1")
        .bind(ms(before))
        .execute(&mut *conn)
        .await?;
    // A claim's record goes with the last unsent row under its token, which
    // a retry would replay. That is usually a row created before the claim,
    // so pruned above, but a claim takes rows created after it too, such as
    // those of a server whose clock runs ahead: such a claim is kept until
    // its rows are sent or pruned. Sent rows play no part in a replay.
    sqlx::query(
        "DELETE FROM alert_outbox_claims WHERE claimed_at < $1 AND NOT EXISTS \
         (SELECT 1 FROM alert_outbox WHERE alert_outbox.claim_token = alert_outbox_claims.token \
         AND alert_outbox.sent_at IS NULL)",
    )
    .bind(ms(before))
    .execute(&mut *conn)
    .await?;
    Ok(OutboxPruned {
        deleted: done.rows_affected(),
        unsent: super::count(unsent),
    })
}
