//! Monitor state, incidents and incident notes.

use std::collections::HashMap;

use sqlx::types::Json;
use sqlx::{Executor, FromRow, QueryBuilder};
use uptimefish_core::{Failure, Incident, MonitorId, MonitorState, Timestamp};

use super::dashboard::MAX_QUERY_BYTES;
use super::groups::{distinct, push_ids};
use super::{Conn, Db, LOCK_MONITOR, Pool, id_from, lock_row, ms, one, sql_id, time};
use crate::dashboard::contains_pattern;
use crate::error::{Result, StorageError};
use crate::id::{AccountId, IncidentId, NoteId};
use crate::incident::check_note;
use crate::{IncidentCounts, IncidentFilter, IncidentNote, IncidentRecord, Page};

/// Saves a monitor's state. `NotFound` if the monitor is gone.
pub(super) async fn save_state(
    conn: &mut Conn,
    monitor: MonitorId,
    state: &MonitorState,
) -> Result<()> {
    let done = sqlx::query(
        "INSERT INTO monitor_states (monitor_id, state) \
         SELECT $1, $2 WHERE EXISTS (SELECT 1 FROM monitors WHERE id = $1) \
         ON CONFLICT (monitor_id) DO UPDATE SET state = excluded.state",
    )
    .bind(sql_id(monitor.get()))
    .bind(Json(state))
    .execute(conn)
    .await?;
    one(done.rows_affected())
}

pub(super) async fn states(
    pool: &Pool,
    account: Option<AccountId>,
) -> Result<Vec<(MonitorId, MonitorState)>> {
    let rows: Vec<(i64, Json<MonitorState>)> = match account {
        None => {
            sqlx::query_as("SELECT monitor_id, state FROM monitor_states ORDER BY monitor_id")
                .fetch_all(pool)
                .await?
        }
        Some(account) => {
            sqlx::query_as(
                "SELECT s.monitor_id, s.state FROM monitor_states s \
                 JOIN monitors m ON m.id = s.monitor_id WHERE m.account_id = $1 \
                 ORDER BY s.monitor_id",
            )
            .bind(sql_id(account.get()))
            .fetch_all(pool)
            .await?
        }
    };
    Ok(rows
        .into_iter()
        .map(|(id, state)| (MonitorId(id_from(id)), state.0))
        .collect())
}

pub(super) async fn state(
    pool: &Pool,
    account: AccountId,
    monitor: MonitorId,
) -> Result<Option<MonitorState>> {
    let row: Option<(Json<MonitorState>,)> = sqlx::query_as(
        "SELECT s.state FROM monitor_states s JOIN monitors m ON m.id = s.monitor_id \
         WHERE s.monitor_id = $1 AND m.account_id = $2",
    )
    .bind(sql_id(monitor.get()))
    .bind(sql_id(account.get()))
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(state,)| state.0))
}

macro_rules! tables {
    () => {
        " FROM incidents i JOIN monitors m ON m.id = i.monitor_id"
    };
}

macro_rules! columns {
    () => {
        concat!(
            "i.id, m.account_id, i.monitor_id, i.started_at, i.resolved_at, i.cause",
            tables!()
        )
    };
}

#[derive(FromRow)]
struct IncidentRow {
    id: i64,
    account_id: i64,
    monitor_id: i64,
    started_at: i64,
    resolved_at: Option<i64>,
    cause: Json<Failure>,
}

impl From<IncidentRow> for IncidentRecord {
    fn from(row: IncidentRow) -> Self {
        IncidentRecord {
            id: IncidentId(id_from(row.id)),
            account: AccountId(id_from(row.account_id)),
            incident: Incident {
                monitor: MonitorId(id_from(row.monitor_id)),
                started_at: time(row.started_at),
                resolved_at: row.resolved_at.map(time),
                cause: row.cause.0,
            },
        }
    }
}

async fn by_id(conn: &mut Conn, id: i64) -> Result<IncidentRecord> {
    let row: IncidentRow = sqlx::query_as(concat!("SELECT ", columns!(), " WHERE i.id = $1"))
        .bind(id)
        .fetch_one(conn)
        .await?;
    Ok(row.into())
}

/// `NotFound` if the monitor is gone; `Conflict(OpenIncident)` if one is open.
/// Locks the monitor, so a concurrent resolve waits and then sees the
/// incident.
pub(super) async fn open(conn: &mut Conn, incident: &Incident) -> Result<IncidentRecord> {
    let monitor = sql_id(incident.monitor.get());
    lock_row(&mut *conn, LOCK_MONITOR, monitor).await?;
    let (id,): (i64,) = sqlx::query_as(
        "INSERT INTO incidents (monitor_id, started_at, resolved_at, cause) \
         VALUES ($1, $2, $3, $4) RETURNING id",
    )
    .bind(monitor)
    .bind(ms(incident.started_at))
    .bind(incident.resolved_at.map(ms))
    .bind(Json(incident.cause))
    .fetch_one(&mut *conn)
    .await?;
    by_id(conn, id).await
}

/// Resolves the open incident, if any. A resolution time before the start,
/// from clock skew between nodes, is moved up to the start. Locks the
/// monitor like [`open`]; `NotFound` if it is gone.
pub(super) async fn resolve(
    conn: &mut Conn,
    monitor: MonitorId,
    at: Timestamp,
) -> Result<Option<IncidentRecord>> {
    lock_row(&mut *conn, LOCK_MONITOR, sql_id(monitor.get())).await?;
    let resolved: Option<(i64,)> = sqlx::query_as(
        "UPDATE incidents \
         SET resolved_at = CASE WHEN $1 < started_at THEN started_at ELSE $1 END \
         WHERE monitor_id = $2 AND resolved_at IS NULL RETURNING id",
    )
    .bind(ms(at))
    .bind(sql_id(monitor.get()))
    .fetch_optional(&mut *conn)
    .await?;
    match resolved {
        Some((id,)) => Ok(Some(by_id(conn, id).await?)),
        None => Ok(None),
    }
}

pub(super) async fn open_for(
    pool: &Pool,
    account: AccountId,
    monitor: MonitorId,
) -> Result<Option<IncidentRecord>> {
    let row: Option<IncidentRow> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " WHERE i.monitor_id = $1 AND m.account_id = $2 AND i.resolved_at IS NULL"
    ))
    .bind(sql_id(monitor.get()))
    .bind(sql_id(account.get()))
    .fetch_optional(pool)
    .await?;
    Ok(row.map(IncidentRecord::from))
}

pub(super) async fn get<'e>(
    executor: impl Executor<'e, Database = Db>,
    account: AccountId,
    id: IncidentId,
) -> Result<IncidentRecord> {
    let row: IncidentRow = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " WHERE i.id = $1 AND m.account_id = $2"
    ))
    .bind(sql_id(id.get()))
    .bind(sql_id(account.get()))
    .fetch_one(executor)
    .await?;
    Ok(row.into())
}

/// See [`Storage::filtered_incidents`](crate::Storage::filtered_incidents).
pub(super) async fn list(
    pool: &Pool,
    account: AccountId,
    filter: &IncidentFilter,
    page: Page,
) -> Result<Vec<IncidentRecord>> {
    let (limit, offset) = page.sql();
    let mut query = QueryBuilder::<Db>::new(concat!("SELECT ", columns!()));
    push_scope(&mut query, account, filter)?;
    match filter.open {
        None => {}
        Some(true) => {
            query.push(" AND i.resolved_at IS NULL");
        }
        Some(false) => {
            query.push(" AND i.resolved_at IS NOT NULL");
        }
    }
    query.push(" ORDER BY i.started_at DESC, i.id DESC LIMIT ");
    query.push_bind(limit);
    query.push(" OFFSET ");
    query.push_bind(offset);
    let rows: Vec<IncidentRow> = query.build_query_as().fetch_all(pool).await?;
    Ok(rows.into_iter().map(IncidentRecord::from).collect())
}

/// See [`Storage::incident_counts`](crate::Storage::incident_counts).
pub(super) async fn counts(
    pool: &Pool,
    account: AccountId,
    filter: &IncidentFilter,
) -> Result<IncidentCounts> {
    // COUNT of a column leaves out its NULLs.
    let mut query = QueryBuilder::<Db>::new(concat!(
        "SELECT COUNT(*) - COUNT(i.resolved_at), COUNT(i.resolved_at)",
        tables!()
    ));
    push_scope(&mut query, account, filter)?;
    let (open, resolved): (i64, i64) = query.build_query_as().fetch_one(pool).await?;
    Ok(IncidentCounts {
        open: u64::try_from(open).unwrap_or(0),
        resolved: u64::try_from(resolved).unwrap_or(0),
    })
}

/// Appends the `WHERE` clause for the account and everything in `filter`
/// but `open`.
fn push_scope(
    query: &mut QueryBuilder<Db>,
    account: AccountId,
    filter: &IncidentFilter,
) -> Result<()> {
    query.push(" WHERE m.account_id = ");
    query.push_bind(sql_id(account.get()));
    if let Some(monitor) = filter.monitor {
        query.push(" AND i.monitor_id = ");
        query.push_bind(sql_id(monitor.get()));
    }
    if !filter.monitors.is_empty() {
        let ids: Vec<i64> = filter.monitors.iter().map(|id| sql_id(id.get())).collect();
        query.push(" AND i.monitor_id IN ");
        push_ids(query, &ids);
    }
    if let Some(since) = filter.since {
        query.push(" AND (i.resolved_at IS NULL OR i.resolved_at >= ");
        query.push_bind(ms(since));
        query.push(")");
    }
    let text = filter.text.as_deref().unwrap_or_default().trim();
    if !text.is_empty() {
        push_text(query, text)?;
    }
    Ok(())
}

/// Appends the condition that the monitor's name or the cause contains
/// `text`.
///
/// Both sides of each `LIKE` go through the database's own `LOWER`, which
/// on SQLite, and on Postgres with the C locale, changes ASCII letters only:
/// lowercased here instead, a name with a capital outside ASCII would not
/// match itself.
fn push_text(query: &mut QueryBuilder<Db>, text: &str) -> Result<()> {
    if text.len() > MAX_QUERY_BYTES {
        return Err(StorageError::Invalid("the search is too long"));
    }
    // Postgres refuses it in any text, which would look like a failure here.
    if text.contains('\0') {
        return Err(StorageError::Invalid("the search contains a NUL"));
    }
    let pattern = contains_pattern(text);
    query.push(" AND (LOWER(m.name) LIKE LOWER(");
    query.push_bind(pattern.clone());
    query.push(") ESCAPE '\\'");
    // The cause is stored as JSON whose words are not the ones shown, so
    // look for the kinds whose shown words match. A status is shown with
    // its code, so the database puts those words together.
    let lower = text.to_lowercase();
    let kinds: Vec<&str> = Failure::FIXED
        .into_iter()
        .filter(|failure| failure.to_string().to_lowercase().contains(&lower))
        .map(Failure::kind)
        .collect();
    if !kinds.is_empty() {
        query.push(" OR (i.cause ->> 'kind') IN (");
        let mut list = query.separated(", ");
        for kind in kinds {
            list.push_bind(kind);
        }
        query.push(")");
    }
    query.push(
        " OR ((i.cause ->> 'kind') = 'status' \
         AND LOWER('HTTP ' || (i.cause ->> 'code')) LIKE LOWER(",
    );
    query.push_bind(pattern);
    query.push(") ESCAPE '\\'))");
    Ok(())
}

pub(super) async fn list_for_monitor(
    conn: &mut Conn,
    monitor: MonitorId,
    page: Page,
) -> Result<Vec<IncidentRecord>> {
    let (limit, offset) = page.sql();
    let rows: Vec<IncidentRow> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " WHERE i.monitor_id = $1 ORDER BY i.started_at DESC, i.id DESC LIMIT $2 OFFSET $3"
    ))
    .bind(sql_id(monitor.get()))
    .bind(limit)
    .bind(offset)
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().map(IncidentRecord::from).collect())
}

/// See [`Storage::recent_incidents`](crate::Storage::recent_incidents).
pub(super) async fn recent(
    conn: &mut Conn,
    account: AccountId,
    monitors: &[MonitorId],
    since: Timestamp,
    limit: u32,
) -> Result<Vec<(IncidentRecord, Vec<IncidentNote>)>> {
    let monitors = distinct(monitors)?;
    if monitors.is_empty() {
        return Ok(Vec::new());
    }
    let mut query =
        QueryBuilder::<Db>::new(concat!("SELECT ", columns!(), " WHERE m.account_id = "));
    query.push_bind(sql_id(account.get()));
    query.push(" AND (i.resolved_at IS NULL OR i.started_at >= ");
    query.push_bind(ms(since));
    query.push(") AND i.monitor_id IN ");
    push_ids(&mut query, &monitors);
    query.push(
        " ORDER BY CASE WHEN i.resolved_at IS NULL THEN 0 ELSE 1 END, \
         i.started_at DESC, i.id DESC LIMIT ",
    );
    query.push_bind(i64::from(limit));
    let rows: Vec<IncidentRow> = query.build_query_as().fetch_all(&mut *conn).await?;
    let ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }

    let mut query = QueryBuilder::<Db>::new(
        "SELECT id, incident_id, at, body FROM incident_notes WHERE incident_id IN ",
    );
    push_ids(&mut query, &ids);
    query.push(" ORDER BY at, id");
    let mut notes: HashMap<i64, Vec<IncidentNote>> = HashMap::new();
    for row in query.build_query_as::<NoteRow>().fetch_all(conn).await? {
        notes.entry(row.incident_id).or_default().push(row.into());
    }
    Ok(rows
        .into_iter()
        .map(|row| {
            let notes = notes.remove(&row.id).unwrap_or_default();
            (row.into(), notes)
        })
        .collect())
}

#[derive(FromRow)]
struct NoteRow {
    id: i64,
    incident_id: i64,
    at: i64,
    body: String,
}

impl From<NoteRow> for IncidentNote {
    fn from(row: NoteRow) -> Self {
        IncidentNote {
            id: NoteId(id_from(row.id)),
            incident: IncidentId(id_from(row.incident_id)),
            at: time(row.at),
            body: row.body,
        }
    }
}

pub(super) async fn add_note(
    pool: &Pool,
    account: AccountId,
    incident: IncidentId,
    at: Timestamp,
    body: &str,
) -> Result<IncidentNote> {
    check_note(body)?;
    let row: Option<NoteRow> = sqlx::query_as(
        "INSERT INTO incident_notes (incident_id, at, body) \
         SELECT i.id, $2, $3 FROM incidents i JOIN monitors m ON m.id = i.monitor_id \
         WHERE i.id = $1 AND m.account_id = $4 \
         RETURNING id, incident_id, at, body",
    )
    .bind(sql_id(incident.get()))
    .bind(ms(at))
    .bind(body)
    .bind(sql_id(account.get()))
    .fetch_optional(pool)
    .await?;
    row.map(IncidentNote::from).ok_or(StorageError::NotFound)
}

pub(super) async fn notes(conn: &mut Conn, incident: IncidentId) -> Result<Vec<IncidentNote>> {
    let rows: Vec<NoteRow> = sqlx::query_as(
        "SELECT id, incident_id, at, body FROM incident_notes WHERE incident_id = $1 \
         ORDER BY at, id",
    )
    .bind(sql_id(incident.get()))
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().map(IncidentNote::from).collect())
}

pub(super) async fn delete_note(pool: &Pool, account: AccountId, id: NoteId) -> Result<()> {
    let done = sqlx::query(
        "DELETE FROM incident_notes WHERE id = $1 AND incident_id IN \
         (SELECT i.id FROM incidents i JOIN monitors m ON m.id = i.monitor_id \
         WHERE m.account_id = $2)",
    )
    .bind(sql_id(id.get()))
    .bind(sql_id(account.get()))
    .execute(pool)
    .await?;
    one(done.rows_affected())
}
