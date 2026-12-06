//! Status pages and the monitors shown on them.

use std::collections::HashSet;

use sqlx::{Executor, FromRow};
use uptimeworker_core::{MonitorId, Timestamp};

use super::{Conn, Db, LOCK_PAGE, Pool, id_from, lock_row, ms, one, sql_id, time};
use crate::error::{Result, StorageError};
use crate::id::{AccountId, SectionId, StatusPageId};
use crate::status_page::{
    MAX_PAGE_MONITORS, MAX_PAGE_SECTIONS, check_display_name, check_section_name, is_valid_slug,
    normalize_hostname,
};
use crate::{SectionInput, StatusPage, StatusPageInput, StatusPageMonitor, StatusPageSection};

macro_rules! columns {
    () => {
        "id, account_id, slug, title, description, published, custom_hostname, created_at, \
         updated_at, bar_window, subscriptions_enabled"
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
    bar_window: String,
    subscriptions_enabled: bool,
}

impl TryFrom<PageRow> for StatusPage {
    type Error = StorageError;

    fn try_from(row: PageRow) -> Result<Self> {
        Ok(StatusPage {
            id: StatusPageId(id_from(row.id)),
            account: AccountId(id_from(row.account_id)),
            slug: row.slug,
            title: row.title,
            description: row.description,
            published: row.published,
            custom_hostname: row.custom_hostname,
            bar_window: row
                .bar_window
                .parse()
                .map_err(|_| StorageError::bad_value("bar window"))?,
            subscriptions_enabled: row.subscriptions_enabled,
            created_at: time(row.created_at),
            updated_at: time(row.updated_at),
        })
    }
}

/// Run in a transaction.
pub(super) async fn create(
    conn: &mut Conn,
    account: AccountId,
    page: &StatusPageInput,
    now: Timestamp,
) -> Result<StatusPage> {
    let page = page.normalized()?;
    let row: PageRow = sqlx::query_as(concat!(
        "INSERT INTO status_pages (account_id, slug, title, description, published, \
         custom_hostname, created_at, updated_at, bar_window, subscriptions_enabled) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $7, $8, $9) RETURNING ",
        columns!()
    ))
    .bind(sql_id(account.get()))
    .bind(&page.slug)
    .bind(&page.title)
    .bind(&page.description)
    .bind(page.published)
    .bind(page.custom_hostname.as_deref())
    .bind(ms(now))
    .bind(page.bar_window.as_str())
    .bind(page.subscriptions_enabled)
    .fetch_one(&mut *conn)
    .await?;
    let page = StatusPage::try_from(row)?;
    // Every page has at least one section to put monitors in.
    sqlx::query("INSERT INTO status_page_sections (page_id, name, position) VALUES ($1, '', 0)")
        .bind(sql_id(page.id.get()))
        .execute(conn)
        .await?;
    Ok(page)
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
    row.try_into()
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
    rows.into_iter().map(StatusPage::try_from).collect()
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
         custom_hostname = $5, updated_at = $6, bar_window = $9, subscriptions_enabled = $10 \
         WHERE id = $7 AND account_id = $8 RETURNING ",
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
    .bind(page.bar_window.as_str())
    .bind(page.subscriptions_enabled)
    .fetch_one(pool)
    .await?;
    row.try_into()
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
    row.map(StatusPage::try_from).transpose()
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
    row.map(StatusPage::try_from).transpose()
}

/// Checks a page's sections before touching the database.
pub(super) fn check_sections(sections: &[SectionInput]) -> Result<()> {
    if sections.len() > MAX_PAGE_SECTIONS {
        return Err(StorageError::Invalid("too many sections on one page"));
    }
    let total: usize = sections.iter().map(|s| s.monitors.len()).sum();
    if total > MAX_PAGE_MONITORS {
        return Err(StorageError::Invalid("too many monitors on one page"));
    }
    let mut seen = HashSet::new();
    for section in sections {
        check_section_name(&section.name)?;
        for entry in &section.monitors {
            if !seen.insert(entry.monitor) {
                return Err(StorageError::Invalid("a monitor is listed twice"));
            }
            check_display_name(entry.display_name.as_deref())?;
        }
    }
    Ok(())
}

/// Checks a page's flat monitor list before touching the database.
pub(super) fn check_monitors(monitors: &[StatusPageMonitor]) -> Result<()> {
    check_sections(&[SectionInput {
        name: String::new(),
        monitors: monitors.to_vec(),
    }])
}

/// Replaces the page's sections and monitors. The caller has checked the
/// input and that the page is in the account, and runs this in a
/// transaction. Locks the page so two concurrent replacements cannot both
/// delete nothing and then both insert.
pub(super) async fn set_sections(
    conn: &mut Conn,
    account: AccountId,
    page: StatusPageId,
    sections: &[SectionInput],
) -> Result<()> {
    lock_row(&mut *conn, LOCK_PAGE, sql_id(page.get())).await?;
    for entry in sections.iter().flat_map(|s| &s.monitors) {
        super::ensure_monitor(&mut *conn, account, entry.monitor).await?;
    }
    // Deleting the sections deletes their monitor rows too.
    sqlx::query("DELETE FROM status_page_monitors WHERE page_id = $1")
        .bind(sql_id(page.get()))
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM status_page_sections WHERE page_id = $1")
        .bind(sql_id(page.get()))
        .execute(&mut *conn)
        .await?;
    let mut position = 0_i64;
    for (index, section) in (0_i64..).zip(sections) {
        let (section_id,): (i64,) = sqlx::query_as(
            "INSERT INTO status_page_sections (page_id, name, position) VALUES ($1, $2, $3) \
             RETURNING id",
        )
        .bind(sql_id(page.get()))
        .bind(section.name.trim())
        .bind(index)
        .fetch_one(&mut *conn)
        .await?;
        for entry in &section.monitors {
            sqlx::query(
                "INSERT INTO status_page_monitors \
                 (page_id, monitor_id, position, display_name, section_id) \
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(sql_id(page.get()))
            .bind(sql_id(entry.monitor.get()))
            .bind(position)
            .bind(entry.display_name.as_deref())
            .bind(section_id)
            .execute(&mut *conn)
            .await?;
            position += 1;
        }
    }
    Ok(())
}

/// Replaces the page's monitors with one section, named like its first
/// section was.
pub(super) async fn set_monitors(
    conn: &mut Conn,
    account: AccountId,
    page: StatusPageId,
    monitors: &[StatusPageMonitor],
) -> Result<()> {
    let name: Option<(String,)> = sqlx::query_as(
        "SELECT name FROM status_page_sections WHERE page_id = $1 ORDER BY position, id LIMIT 1",
    )
    .bind(sql_id(page.get()))
    .fetch_optional(&mut *conn)
    .await?;
    let section = SectionInput {
        name: name.map(|(name,)| name).unwrap_or_default(),
        monitors: monitors.to_vec(),
    };
    set_sections(conn, account, page, std::slice::from_ref(&section)).await
}

#[derive(FromRow)]
struct EntryRow {
    section_id: i64,
    monitor_id: i64,
    display_name: Option<String>,
}

pub(super) async fn sections(
    conn: &mut Conn,
    page: StatusPageId,
) -> Result<Vec<StatusPageSection>> {
    let heads: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, name FROM status_page_sections WHERE page_id = $1 ORDER BY position, id",
    )
    .bind(sql_id(page.get()))
    .fetch_all(&mut *conn)
    .await?;
    let entries: Vec<EntryRow> = sqlx::query_as(
        "SELECT section_id, monitor_id, display_name FROM status_page_monitors \
         WHERE page_id = $1 AND section_id IS NOT NULL ORDER BY position",
    )
    .bind(sql_id(page.get()))
    .fetch_all(conn)
    .await?;
    let mut sections: Vec<StatusPageSection> = heads
        .into_iter()
        .map(|(id, name)| StatusPageSection {
            id: SectionId(id_from(id)),
            name,
            monitors: Vec::new(),
        })
        .collect();
    for entry in entries {
        let id = SectionId(id_from(entry.section_id));
        if let Some(section) = sections.iter_mut().find(|s| s.id == id) {
            section.monitors.push(StatusPageMonitor {
                monitor: MonitorId(id_from(entry.monitor_id)),
                display_name: entry.display_name,
            });
        }
    }
    Ok(sections)
}

/// Every listed monitor, section by section.
pub(super) async fn monitors(
    conn: &mut Conn,
    page: StatusPageId,
) -> Result<Vec<StatusPageMonitor>> {
    Ok(sections(conn, page)
        .await?
        .into_iter()
        .flat_map(|section| section.monitors)
        .collect())
}
