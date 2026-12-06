//! Status pages and the monitors shown on them.

use std::collections::HashSet;

use sqlx::{Executor, FromRow};
use uptimeworker_core::{MonitorId, Timestamp};

use super::{Conn, Db, LOCK_PAGE, Pool, id_from, lock_row, ms, one, sql_id, time};
use crate::error::{Result, StorageError};
use crate::id::{AccountId, StatusPageId};
use crate::status_page::{
    MAX_PAGE_MONITORS, check_display_name, is_valid_slug, normalize_hostname,
};
use crate::{StatusPage, StatusPageInput, StatusPageMonitor};

macro_rules! columns {
    () => {
        "id, account_id, slug, title, description, published, custom_hostname, created_at, \
         updated_at"
    };
}

#[derive(FromRow)]
struct PageRow {
    id: i64,
    account_id: i64,
    slug: String,
    title: String,
    description: String,
    published: bool,
    custom_hostname: Option<String>,
    created_at: i64,
    updated_at: i64,
}

impl From<PageRow> for StatusPage {
    fn from(row: PageRow) -> Self {
        StatusPage {
            id: StatusPageId(id_from(row.id)),
            account: AccountId(id_from(row.account_id)),
            slug: row.slug,
            title: row.title,
            description: row.description,
            published: row.published,
            custom_hostname: row.custom_hostname,
            created_at: time(row.created_at),
            updated_at: time(row.updated_at),
        }
    }
}

pub(super) async fn create(
    pool: &Pool,
    account: AccountId,
    page: &StatusPageInput,
    now: Timestamp,
) -> Result<StatusPage> {
    let page = page.normalized()?;
    let row: PageRow = sqlx::query_as(concat!(
        "INSERT INTO status_pages (account_id, slug, title, description, published, \
         custom_hostname, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $7) RETURNING ",
        columns!()
    ))
    .bind(sql_id(account.get()))
    .bind(&page.slug)
    .bind(&page.title)
    .bind(&page.description)
    .bind(page.published)
    .bind(page.custom_hostname.as_deref())
    .bind(ms(now))
    .fetch_one(pool)
    .await?;
    Ok(row.into())
}

pub(super) async fn get<'e>(
    executor: impl Executor<'e, Database = Db>,
    account: AccountId,
    id: StatusPageId,
) -> Result<StatusPage> {
    let row: PageRow = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM status_pages WHERE id = $1 AND account_id = $2"
    ))
    .bind(sql_id(id.get()))
    .bind(sql_id(account.get()))
    .fetch_one(executor)
    .await?;
    Ok(row.into())
}

pub(super) async fn list(pool: &Pool, account: AccountId) -> Result<Vec<StatusPage>> {
    let rows: Vec<PageRow> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM status_pages WHERE account_id = $1 ORDER BY id"
    ))
    .bind(sql_id(account.get()))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(StatusPage::from).collect())
}

pub(super) async fn update(
    pool: &Pool,
    account: AccountId,
    id: StatusPageId,
    page: &StatusPageInput,
    now: Timestamp,
) -> Result<StatusPage> {
    let page = page.normalized()?;
    let row: PageRow = sqlx::query_as(concat!(
        "UPDATE status_pages SET slug = $1, title = $2, description = $3, published = $4, \
         custom_hostname = $5, updated_at = $6 WHERE id = $7 AND account_id = $8 RETURNING ",
        columns!()
    ))
    .bind(&page.slug)
    .bind(&page.title)
    .bind(&page.description)
    .bind(page.published)
    .bind(page.custom_hostname.as_deref())
    .bind(ms(now))
    .bind(sql_id(id.get()))
    .bind(sql_id(account.get()))
    .fetch_one(pool)
    .await?;
    Ok(row.into())
}

pub(super) async fn delete(pool: &Pool, account: AccountId, id: StatusPageId) -> Result<()> {
    let done = sqlx::query("DELETE FROM status_pages WHERE id = $1 AND account_id = $2")
        .bind(sql_id(id.get()))
        .bind(sql_id(account.get()))
        .execute(pool)
        .await?;
    one(done.rows_affected())
}

pub(super) async fn by_slug(pool: &Pool, slug: &str) -> Result<Option<StatusPage>> {
    if !is_valid_slug(slug) {
        return Ok(None);
    }
    let row: Option<PageRow> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM status_pages WHERE slug = $1"
    ))
    .bind(slug)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(StatusPage::from))
}

pub(super) async fn by_hostname(pool: &Pool, hostname: &str) -> Result<Option<StatusPage>> {
    let Ok(hostname) = normalize_hostname(hostname) else {
        return Ok(None);
    };
    let row: Option<PageRow> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM status_pages WHERE custom_hostname = $1"
    ))
    .bind(hostname)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(StatusPage::from))
}

/// Checks a page's monitor list before touching the database.
pub(super) fn check_monitors(monitors: &[StatusPageMonitor]) -> Result<()> {
    if monitors.len() > MAX_PAGE_MONITORS {
        return Err(StorageError::Invalid("too many monitors on one page"));
    }
    let mut seen = HashSet::new();
    for entry in monitors {
        if !seen.insert(entry.monitor) {
            return Err(StorageError::Invalid("a monitor is listed twice"));
        }
        check_display_name(entry.display_name.as_deref())?;
    }
    Ok(())
}

/// Replaces the page's monitors. The caller has checked the page is in the
/// account and runs this in a transaction. Locks the page so two concurrent
/// replacements cannot both delete nothing and then both insert.
pub(super) async fn set_monitors(
    conn: &mut Conn,
    account: AccountId,
    page: StatusPageId,
    monitors: &[StatusPageMonitor],
) -> Result<()> {
    lock_row(&mut *conn, LOCK_PAGE, sql_id(page.get())).await?;
    for entry in monitors {
        super::ensure_monitor(&mut *conn, account, entry.monitor).await?;
    }
    sqlx::query("DELETE FROM status_page_monitors WHERE page_id = $1")
        .bind(sql_id(page.get()))
        .execute(&mut *conn)
        .await?;
    for (position, entry) in (0_i64..).zip(monitors) {
        sqlx::query(
            "INSERT INTO status_page_monitors (page_id, monitor_id, position, display_name) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(sql_id(page.get()))
        .bind(sql_id(entry.monitor.get()))
        .bind(position)
        .bind(entry.display_name.as_deref())
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

pub(super) async fn monitors(
    conn: &mut Conn,
    page: StatusPageId,
) -> Result<Vec<StatusPageMonitor>> {
    let rows: Vec<(i64, Option<String>)> = sqlx::query_as(
        "SELECT monitor_id, display_name FROM status_page_monitors WHERE page_id = $1 \
         ORDER BY position",
    )
    .bind(sql_id(page.get()))
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, display_name)| StatusPageMonitor {
            monitor: MonitorId(id_from(id)),
            display_name,
        })
        .collect())
}
