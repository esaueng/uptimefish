//! Maintenance windows and the monitors they cover.

use std::collections::{BTreeSet, HashMap};

use sqlx::{FromRow, QueryBuilder};
use uptimefish_core::{MonitorId, Timestamp};

use super::groups::{ensure_monitors, push_ids};
use super::{Conn, Db, Pool, id_from, ms, one, sql_id, time};
use crate::error::{Result, StorageError};
use crate::id::{AccountId, MaintenanceId, StatusPageId};
use crate::maintenance::MAX_WINDOW_MONITORS;
use crate::{ClaimClock, MaintenanceFilter, MaintenanceInput, MaintenanceWindow, Page};

macro_rules! columns {
    () => {
        "id, account_id, title, description, starts_at, ends_at, start_notified, \
         created_at, updated_at"
    };
}

#[derive(FromRow)]
struct WindowRow {
    id: i64,
    account_id: i64,
    title: String,
    description: String,
    starts_at: i64,
    ends_at: i64,
    start_notified: bool,
    created_at: i64,
    updated_at: i64,
}

impl WindowRow {
    fn into_window(self, monitors: Vec<MonitorId>) -> MaintenanceWindow {
        MaintenanceWindow {
            id: MaintenanceId(id_from(self.id)),
            account: AccountId(id_from(self.account_id)),
            title: self.title,
            description: self.description,
            starts_at: time(self.starts_at),
            ends_at: time(self.ends_at),
            monitors,
            start_notified: self.start_notified,
            created_at: time(self.created_at),
            updated_at: time(self.updated_at),
        }
    }
}

/// Attaches each window's monitors, read in one statement. With `page`,
/// only monitors that page lists.
async fn with_monitors(
    conn: &mut Conn,
    rows: Vec<WindowRow>,
    page: Option<StatusPageId>,
) -> Result<Vec<MaintenanceWindow>> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
    let mut query =
        QueryBuilder::<Db>::new("SELECT mm.window_id, mm.monitor_id FROM maintenance_monitors mm");
    if let Some(page) = page {
        query.push(
            " JOIN status_page_monitors spm ON spm.monitor_id = mm.monitor_id AND spm.page_id = ",
        );
        query.push_bind(sql_id(page.get()));
    }
    query.push(" WHERE mm.window_id IN ");
    push_ids(&mut query, &ids);
    query.push(" ORDER BY mm.window_id, mm.monitor_id");
    let links: Vec<(i64, i64)> = query.build_query_as().fetch_all(conn).await?;
    let mut by_window: HashMap<i64, Vec<MonitorId>> = HashMap::new();
    for (window, monitor) in links {
        by_window
            .entry(window)
            .or_default()
            .push(MonitorId(id_from(monitor)));
    }
    Ok(rows
        .into_iter()
        .map(|row| {
            let monitors = by_window.remove(&row.id).unwrap_or_default();
            row.into_window(monitors)
        })
        .collect())
}

/// Checks the input and its monitors. Run in a transaction.
async fn checked_monitors(
    conn: &mut Conn,
    account: AccountId,
    input: &MaintenanceInput,
) -> Result<Vec<i64>> {
    input.check()?;
    let ids: Vec<i64> = input
        .monitors
        .iter()
        .map(|id| sql_id(id.get()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if ids.len() > MAX_WINDOW_MONITORS {
        return Err(StorageError::Invalid(
            "a maintenance window covers at most 1000 monitors",
        ));
    }
    if !ids.is_empty() {
        ensure_monitors(&mut *conn, account, &ids).await?;
    }
    Ok(ids)
}

async fn link(conn: &mut Conn, window: i64, monitors: &[i64]) -> Result<()> {
    sqlx::query("DELETE FROM maintenance_monitors WHERE window_id = $1")
        .bind(window)
        .execute(&mut *conn)
        .await?;
    for monitor in monitors {
        sqlx::query("INSERT INTO maintenance_monitors (window_id, monitor_id) VALUES ($1, $2)")
            .bind(window)
            .bind(*monitor)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Run in a transaction.
pub(super) async fn create(
    conn: &mut Conn,
    account: AccountId,
    input: &MaintenanceInput,
    now: Timestamp,
) -> Result<MaintenanceWindow> {
    let monitors = checked_monitors(&mut *conn, account, input).await?;
    let row: WindowRow = sqlx::query_as(concat!(
        "INSERT INTO maintenance_windows (account_id, title, description, starts_at, \
         ends_at, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $6) RETURNING ",
        columns!()
    ))
    .bind(sql_id(account.get()))
    .bind(input.title.trim())
    .bind(&input.description)
    .bind(ms(input.starts_at))
    .bind(ms(input.ends_at))
    .bind(ms(now))
    .fetch_one(&mut *conn)
    .await?;
    link(&mut *conn, row.id, &monitors).await?;
    Ok(row.into_window(
        monitors
            .into_iter()
            .map(|id| MonitorId(id_from(id)))
            .collect(),
    ))
}

pub(super) async fn get(
    conn: &mut Conn,
    account: AccountId,
    id: MaintenanceId,
) -> Result<MaintenanceWindow> {
    let row: WindowRow = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM maintenance_windows WHERE id = $1 AND account_id = $2"
    ))
    .bind(sql_id(id.get()))
    .bind(sql_id(account.get()))
    .fetch_one(&mut *conn)
    .await?;
    let mut windows = with_monitors(conn, vec![row], None).await?;
    windows.pop().ok_or(StorageError::NotFound)
}

pub(super) async fn list(
    conn: &mut Conn,
    account: AccountId,
    filter: MaintenanceFilter,
    page: Page,
) -> Result<Vec<MaintenanceWindow>> {
    let (limit, offset) = page.sql();
    let (condition, order, at) = match filter {
        MaintenanceFilter::All => ("TRUE", "starts_at DESC, id DESC", 0),
        MaintenanceFilter::Current(now) => ("ends_at > ", "starts_at, id", ms(now)),
        MaintenanceFilter::Past(now) => ("ends_at <= ", "ends_at DESC, id DESC", ms(now)),
    };
    let mut query = QueryBuilder::<Db>::new(concat!(
        "SELECT ",
        columns!(),
        " FROM maintenance_windows WHERE account_id = "
    ));
    query.push_bind(sql_id(account.get()));
    query.push(" AND ");
    query.push(condition);
    if !matches!(filter, MaintenanceFilter::All) {
        query.push_bind(at);
    }
    query.push(" ORDER BY ");
    query.push(order);
    query.push(" LIMIT ");
    query.push_bind(limit);
    query.push(" OFFSET ");
    query.push_bind(offset);
    let rows: Vec<WindowRow> = query.build_query_as().fetch_all(&mut *conn).await?;
    with_monitors(conn, rows, None).await
}

/// Run in a transaction.
pub(super) async fn update(
    conn: &mut Conn,
    account: AccountId,
    id: MaintenanceId,
    input: &MaintenanceInput,
    now: Timestamp,
) -> Result<MaintenanceWindow> {
    let monitors = checked_monitors(&mut *conn, account, input).await?;
    let row: WindowRow = sqlx::query_as(concat!(
        "UPDATE maintenance_windows SET title = $1, description = $2, \
         start_notified = CASE WHEN ends_at <= $5 AND $4 > $5 THEN FALSE ELSE start_notified END, \
         starts_at = $3, ends_at = $4, updated_at = $5 \
         WHERE id = $6 AND account_id = $7 RETURNING ",
        columns!()
    ))
    .bind(input.title.trim())
    .bind(&input.description)
    .bind(ms(input.starts_at))
    .bind(ms(input.ends_at))
    .bind(ms(now))
    .bind(sql_id(id.get()))
    .bind(sql_id(account.get()))
    .fetch_one(&mut *conn)
    .await?;
    link(&mut *conn, row.id, &monitors).await?;
    Ok(row.into_window(
        monitors
            .into_iter()
            .map(|id| MonitorId(id_from(id)))
            .collect(),
    ))
}

pub(super) async fn delete(pool: &Pool, account: AccountId, id: MaintenanceId) -> Result<()> {
    let done = sqlx::query("DELETE FROM maintenance_windows WHERE id = $1 AND account_id = $2")
        .bind(sql_id(id.get()))
        .bind(sql_id(account.get()))
        .execute(pool)
        .await?;
    one(done.rows_affected())
}

pub(super) async fn current(conn: &mut Conn, now: Timestamp) -> Result<Vec<MaintenanceWindow>> {
    let rows: Vec<WindowRow> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM maintenance_windows WHERE ends_at > $1 ORDER BY starts_at, id"
    ))
    .bind(ms(now))
    .fetch_all(&mut *conn)
    .await?;
    with_monitors(conn, rows, None).await
}

/// The account's monitors a window covers at `now`.
pub(super) async fn covered(
    pool: &Pool,
    account: AccountId,
    now: Timestamp,
) -> Result<Vec<MonitorId>> {
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT DISTINCT m.monitor_id FROM maintenance_monitors m          JOIN maintenance_windows w ON w.id = m.window_id          WHERE w.account_id = $1 AND w.starts_at <= $2 AND w.ends_at > $2",
    )
    .bind(sql_id(account.get()))
    .bind(ms(now))
    .fetch_all(pool)
    .await?;
    Ok(ids.into_iter().map(|id| MonitorId(id_from(id))).collect())
}

/// Run in a write transaction holding the window's row. Claims only a
/// window that still has the times the caller read and is running at the
/// claim's time, read once, in `c`.
pub(super) async fn claim_start(
    conn: &mut Conn,
    id: MaintenanceId,
    starts_at: Timestamp,
    ends_at: Timestamp,
    clock: ClaimClock,
) -> Result<bool> {
    const CLAIM: &str = concat!(
        "UPDATE maintenance_windows SET start_notified = TRUE \
         FROM (SELECT COALESCE($4, ",
        clock_ms!(),
        ") AS at) AS c \
         WHERE maintenance_windows.id = $1 AND start_notified = FALSE \
         AND starts_at = $2 AND ends_at = $3 \
         AND starts_at <= c.at AND ends_at > c.at"
    );
    let done = sqlx::query(CLAIM)
        .bind(sql_id(id.get()))
        .bind(ms(starts_at))
        .bind(ms(ends_at))
        .bind(clock.fixed_ms())
        .execute(conn)
        .await?;
    Ok(done.rows_affected() == 1)
}

/// The caller has checked the page is in the account.
pub(super) async fn for_page(
    conn: &mut Conn,
    page: StatusPageId,
    now: Timestamp,
) -> Result<Vec<MaintenanceWindow>> {
    let rows: Vec<WindowRow> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM maintenance_windows w WHERE ends_at > $1 AND EXISTS (\
         SELECT 1 FROM maintenance_monitors mm JOIN status_page_monitors spm \
         ON spm.monitor_id = mm.monitor_id WHERE mm.window_id = w.id AND spm.page_id = $2) \
         ORDER BY starts_at, id"
    ))
    .bind(ms(now))
    .bind(sql_id(page.get()))
    .fetch_all(&mut *conn)
    .await?;
    with_monitors(conn, rows, Some(page)).await
}
