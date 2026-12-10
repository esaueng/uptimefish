//! Push agents, their tokens and the batch ids they have sent.

use sqlx::{Executor, FromRow};
use uptimefish_core::{Interval, LocationId, Timestamp};

use super::{Conn, Db, LOCK_AGENT, Pool, count, id_from, lock_row, ms, one, sql_id, time};
use crate::account::check_name;
use crate::error::{ConflictKind, Result, StorageError};
use crate::id::{AccountId, AgentTokenId};
use crate::{Agent, AgentLiveness, AgentToken, MAX_ACTIVE_AGENT_TOKENS, MonitorRecord, TokenHash};

macro_rules! agent_columns {
    () => {
        "a.id, a.account_id, a.name, a.created_at, a.last_seen_at, a.offline_since"
    };
}

macro_rules! token_columns {
    () => {
        "t.id AS token_id, t.agent_id, t.created_at AS token_created_at, t.last_used_at, \
         t.revoked_at"
    };
}

#[derive(FromRow)]
struct AgentRow {
    id: i64,
    account_id: i64,
    name: String,
    created_at: i64,
    last_seen_at: Option<i64>,
    offline_since: Option<i64>,
}

impl From<AgentRow> for Agent {
    fn from(row: AgentRow) -> Self {
        Agent {
            id: LocationId(id_from(row.id)),
            account: AccountId(id_from(row.account_id)),
            name: row.name,
            created_at: time(row.created_at),
            last_seen_at: row.last_seen_at.map(time),
            offline_since: row.offline_since.map(time),
        }
    }
}

#[derive(FromRow)]
struct TokenRow {
    token_id: i64,
    agent_id: i64,
    token_created_at: i64,
    last_used_at: Option<i64>,
    revoked_at: Option<i64>,
}

impl From<TokenRow> for AgentToken {
    fn from(row: TokenRow) -> Self {
        AgentToken {
            id: AgentTokenId(id_from(row.token_id)),
            agent: LocationId(id_from(row.agent_id)),
            created_at: time(row.token_created_at),
            last_used_at: row.last_used_at.map(time),
            revoked_at: row.revoked_at.map(time),
        }
    }
}

pub(super) async fn create(
    pool: &Pool,
    account: AccountId,
    name: &str,
    now: Timestamp,
) -> Result<Agent> {
    check_name(name)?;
    let row: AgentRow = sqlx::query_as(
        "INSERT INTO agents (account_id, name, created_at) VALUES ($1, $2, $3) \
         RETURNING id, account_id, name, created_at, last_seen_at, offline_since",
    )
    .bind(sql_id(account.get()))
    .bind(name)
    .bind(ms(now))
    .fetch_one(pool)
    .await?;
    Ok(row.into())
}

pub(super) async fn get<'e>(
    executor: impl Executor<'e, Database = Db>,
    account: AccountId,
    id: LocationId,
) -> Result<Agent> {
    let row: AgentRow = sqlx::query_as(concat!(
        "SELECT ",
        agent_columns!(),
        " FROM agents a WHERE a.id = $1 AND a.account_id = $2"
    ))
    .bind(sql_id(id.get()))
    .bind(sql_id(account.get()))
    .fetch_one(executor)
    .await?;
    Ok(row.into())
}

pub(super) async fn list(pool: &Pool, account: AccountId) -> Result<Vec<Agent>> {
    let rows: Vec<AgentRow> = sqlx::query_as(concat!(
        "SELECT ",
        agent_columns!(),
        " FROM agents a WHERE a.account_id = $1 ORDER BY a.id"
    ))
    .bind(sql_id(account.get()))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(Agent::from).collect())
}

pub(super) async fn count_for(pool: &Pool, account: AccountId) -> Result<u32> {
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM agents WHERE account_id = $1")
        .bind(sql_id(account.get()))
        .fetch_one(pool)
        .await?;
    Ok(u32::try_from(n).unwrap_or(u32::MAX))
}

/// Locks the agent's row until the transaction ends. `NotFound` unless it
/// is in the account.
async fn lock(conn: &mut Conn, account: AccountId, id: LocationId) -> Result<()> {
    lock_row(conn, LOCK_AGENT, sql_id(id.get())).await?;
    get(&mut *conn, account, id).await.map(drop)
}

pub(super) async fn delete(conn: &mut Conn, account: AccountId, id: LocationId) -> Result<()> {
    lock(conn, account, id).await?;
    let (assigned,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM monitors WHERE location_id = $1")
            .bind(sql_id(id.get()))
            .fetch_one(&mut *conn)
            .await?;
    if assigned > 0 {
        return Err(StorageError::Conflict(ConflictKind::InUse));
    }
    let done = sqlx::query("DELETE FROM agents WHERE id = $1 AND account_id = $2")
        .bind(sql_id(id.get()))
        .bind(sql_id(account.get()))
        .execute(&mut *conn)
        .await?;
    one(done.rows_affected())
}

pub(super) async fn create_token(
    conn: &mut Conn,
    account: AccountId,
    agent: LocationId,
    token: &TokenHash,
    now: Timestamp,
) -> Result<AgentToken> {
    lock(conn, account, agent).await?;
    let (active,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM agent_tokens WHERE agent_id = $1 AND revoked_at IS NULL",
    )
    .bind(sql_id(agent.get()))
    .fetch_one(&mut *conn)
    .await?;
    if count(active) >= u64::from(MAX_ACTIVE_AGENT_TOKENS) {
        return Err(StorageError::Conflict(ConflictKind::TooManyTokens));
    }
    let row: TokenRow = sqlx::query_as(
        "INSERT INTO agent_tokens (agent_id, token_hash, created_at) VALUES ($1, $2, $3) \
         RETURNING id AS token_id, agent_id, created_at AS token_created_at, last_used_at, \
         revoked_at",
    )
    .bind(sql_id(agent.get()))
    .bind(token.as_bytes().as_slice())
    .bind(ms(now))
    .fetch_one(&mut *conn)
    .await?;
    Ok(row.into())
}

pub(super) async fn tokens(
    conn: &mut Conn,
    account: AccountId,
    agent: LocationId,
) -> Result<Vec<AgentToken>> {
    get(&mut *conn, account, agent).await?;
    let rows: Vec<TokenRow> = sqlx::query_as(concat!(
        "SELECT ",
        token_columns!(),
        " FROM agent_tokens t WHERE t.agent_id = $1 ORDER BY t.id"
    ))
    .bind(sql_id(agent.get()))
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().map(AgentToken::from).collect())
}

/// Revoking a revoked token keeps the first time.
pub(super) async fn revoke_token(
    pool: &Pool,
    account: AccountId,
    agent: LocationId,
    id: AgentTokenId,
    now: Timestamp,
) -> Result<()> {
    let done = sqlx::query(
        "UPDATE agent_tokens SET revoked_at = COALESCE(revoked_at, $1) \
         WHERE id = $2 AND agent_id = $3 \
         AND agent_id IN (SELECT id FROM agents WHERE account_id = $4)",
    )
    .bind(ms(now))
    .bind(sql_id(id.get()))
    .bind(sql_id(agent.get()))
    .bind(sql_id(account.get()))
    .execute(pool)
    .await?;
    one(done.rows_affected())
}

#[derive(FromRow)]
struct TokenAgentRow {
    #[sqlx(flatten)]
    token: TokenRow,
    #[sqlx(flatten)]
    agent: AgentRow,
}

pub(super) async fn by_token(
    pool: &Pool,
    token: &TokenHash,
) -> Result<Option<(AgentToken, Agent)>> {
    let row: Option<TokenAgentRow> = sqlx::query_as(concat!(
        "SELECT ",
        token_columns!(),
        ", ",
        agent_columns!(),
        " FROM agent_tokens t JOIN agents a ON a.id = t.agent_id \
         WHERE t.token_hash = $1 AND t.revoked_at IS NULL"
    ))
    .bind(token.as_bytes().as_slice())
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|row| (row.token.into(), row.agent.into())))
}

/// Times only move forward, as calls can finish out of order.
pub(super) async fn touch(
    conn: &mut Conn,
    agent: LocationId,
    token: AgentTokenId,
    now: Timestamp,
) -> Result<()> {
    let done = sqlx::query(
        "UPDATE agents SET last_seen_at = \
         CASE WHEN last_seen_at IS NULL OR last_seen_at < $1 THEN $1 ELSE last_seen_at END \
         WHERE id = $2",
    )
    .bind(ms(now))
    .bind(sql_id(agent.get()))
    .execute(&mut *conn)
    .await?;
    one(done.rows_affected())?;
    sqlx::query(
        "UPDATE agent_tokens SET last_used_at = \
         CASE WHEN last_used_at IS NULL OR last_used_at < $1 THEN $1 ELSE last_used_at END \
         WHERE id = $2 AND agent_id = $3",
    )
    .bind(ms(now))
    .bind(sql_id(token.get()))
    .bind(sql_id(agent.get()))
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub(super) async fn monitors(
    conn: &mut Conn,
    account: AccountId,
    agent: LocationId,
) -> Result<Vec<MonitorRecord>> {
    get(&mut *conn, account, agent).await?;
    super::monitors::assigned_to(conn, account, agent).await
}

/// `true` if the batch id is new for the agent.
pub(super) async fn batch_seen(pool: &Pool, agent: LocationId, batch_id: &str) -> Result<bool> {
    let seen: Option<String> = sqlx::query_scalar(
        "SELECT batch_id FROM agent_batches WHERE agent_id = $1 AND batch_id = $2",
    )
    .bind(sql_id(agent.get()))
    .bind(batch_id)
    .fetch_optional(pool)
    .await?;
    Ok(seen.is_some())
}

pub(super) async fn record_batch(
    pool: &Pool,
    agent: LocationId,
    batch_id: &str,
    now: Timestamp,
) -> Result<bool> {
    let done = sqlx::query(
        "INSERT INTO agent_batches (agent_id, batch_id, received_at) VALUES ($1, $2, $3) \
         ON CONFLICT (agent_id, batch_id) DO NOTHING",
    )
    .bind(sql_id(agent.get()))
    .bind(batch_id)
    .bind(ms(now))
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

pub(super) async fn prune_batches(pool: &Pool, before: Timestamp) -> Result<u64> {
    let done = sqlx::query("DELETE FROM agent_batches WHERE received_at < $1")
        .bind(ms(before))
        .execute(pool)
        .await?;
    Ok(done.rows_affected())
}

#[derive(FromRow)]
struct LivenessRow {
    #[sqlx(flatten)]
    agent: AgentRow,
    shortest: Option<i64>,
}

pub(super) async fn liveness(pool: &Pool) -> Result<Vec<AgentLiveness>> {
    let rows: Vec<LivenessRow> = sqlx::query_as(concat!(
        "SELECT ",
        agent_columns!(),
        ", (SELECT MIN(m.interval_secs) FROM monitors m \
            WHERE m.location_id = a.id AND m.paused = FALSE) AS shortest \
         FROM agents a ORDER BY a.id"
    ))
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|row| {
            let shortest_interval = row
                .shortest
                .map(|secs| {
                    u32::try_from(secs)
                        .ok()
                        .and_then(|secs| Interval::from_secs(secs).ok())
                        .ok_or(StorageError::bad_value("interval"))
                })
                .transpose()?;
            Ok(AgentLiveness {
                agent: row.agent.into(),
                shortest_interval,
            })
        })
        .collect()
}

/// Marks the agent offline since `since`, or online with `None`, if it is
/// not marked so already. `true` only for the call that changed it.
///
/// The offline mark also needs the last contact to be before `since`: the
/// caller computed `since` from the last contact it read, and a call from
/// the agent since then moves `last_seen_at` past it (contacts are written
/// with the time of the call, which is after the read that found the agent
/// silent). A NULL last contact never matches.
pub(super) async fn set_offline(
    pool: &Pool,
    agent: LocationId,
    since: Option<Timestamp>,
) -> Result<bool> {
    let done = match since {
        Some(since) => {
            sqlx::query(
                "UPDATE agents SET offline_since = $1 \
                 WHERE id = $2 AND offline_since IS NULL AND last_seen_at < $1",
            )
            .bind(ms(since))
            .bind(sql_id(agent.get()))
            .execute(pool)
            .await?
        }
        None => {
            sqlx::query(
                "UPDATE agents SET offline_since = NULL \
                 WHERE id = $1 AND offline_since IS NOT NULL",
            )
            .bind(sql_id(agent.get()))
            .execute(pool)
            .await?
        }
    };
    Ok(done.rows_affected() == 1)
}
