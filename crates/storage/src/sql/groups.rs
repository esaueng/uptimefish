//! Monitor groups, tags and bulk monitor changes.

use std::collections::BTreeSet;

use sqlx::{FromRow, QueryBuilder};
use uptimefish_core::{MonitorId, Timestamp};

use super::{
    Conn, Db, LOCK_TO_DELETE, LOCK_TO_SHARE, LOCK_TO_UPDATE, Pool, id_from, ms, one, sql_id, time,
};
use crate::error::{Result, StorageError};
use crate::group::{MAX_LABELS, label};
use crate::id::{AccountId, MonitorGroupId, TagId};
use crate::{MonitorGroup, Tag};

/// Most ids one bulk change may name.
pub(super) const MAX_BULK: usize = 1000;

#[derive(FromRow)]
struct GroupRow {
    id: i64,
    account_id: i64,
    name: String,
    position: i64,
    created_at: i64,
    updated_at: i64,
}

impl From<GroupRow> for MonitorGroup {
    fn from(row: GroupRow) -> Self {
        MonitorGroup {
            id: MonitorGroupId(id_from(row.id)),
            account: AccountId(id_from(row.account_id)),
            name: row.name,
            position: row.position,
            created_at: time(row.created_at),
            updated_at: time(row.updated_at),
        }
    }
}

#[derive(FromRow)]
struct TagRow {
    id: i64,
    account_id: i64,
    name: String,
    created_at: i64,
}

impl From<TagRow> for Tag {
    fn from(row: TagRow) -> Self {
        Tag {
            id: TagId(id_from(row.id)),
            account: AccountId(id_from(row.account_id)),
            name: row.name,
            created_at: time(row.created_at),
        }
    }
}

macro_rules! group_columns {
    () => {
        "id, account_id, name, position, created_at, updated_at"
    };
}

/// Sorted, deduplicated ids, checked against the bulk limit.
pub(super) fn distinct(ids: &[MonitorId]) -> Result<Vec<i64>> {
    if ids.len() > MAX_BULK {
        return Err(StorageError::Invalid("at most 1000 monitors at once"));
    }
    let set: BTreeSet<i64> = ids.iter().map(|id| sql_id(id.get())).collect();
    Ok(set.into_iter().collect())
}

/// Appends `(a, b, c)` binding each id.
pub(super) fn push_ids(builder: &mut QueryBuilder<Db>, ids: &[i64]) {
    builder.push("(");
    let mut list = builder.separated(", ");
    for &id in ids {
        list.push_bind(id);
    }
    builder.push(")");
}

/// `NotFound` unless every id is a monitor of the account. `ids` must be
/// distinct and not empty.
pub(super) async fn ensure_monitors(
    conn: &mut Conn,
    account: AccountId,
    ids: &[i64],
) -> Result<()> {
    let mut query = QueryBuilder::<Db>::new("SELECT COUNT(*) FROM monitors WHERE account_id = ");
    query.push_bind(sql_id(account.get()));
    query.push(" AND id IN ");
    push_ids(&mut query, ids);
    let (found,): (i64,) = query.build_query_as().fetch_one(conn).await?;
    if usize::try_from(found).ok() == Some(ids.len()) {
        Ok(())
    } else {
        Err(StorageError::NotFound)
    }
}

/// Locks the monitors `ids` in id order, with `lock` (`LOCK_TO_DELETE`,
/// `LOCK_TO_UPDATE` or `LOCK_TO_SHARE`), before a bulk change writes them or
/// rows that refer to them, so that it takes its monitor locks in the same
/// order as a result batch and the two cannot deadlock. `NotFound` unless
/// every id is a monitor of the account. `ids` must be distinct and not
/// empty. Run in a transaction.
async fn lock_monitors(
    conn: &mut Conn,
    account: AccountId,
    ids: &[i64],
    lock: &'static str,
) -> Result<()> {
    let mut query = QueryBuilder::<Db>::new("SELECT id FROM monitors WHERE account_id = ");
    query.push_bind(sql_id(account.get()));
    query.push(" AND id IN ");
    push_ids(&mut query, ids);
    query.push(" ORDER BY id");
    query.push(lock);
    let found: Vec<(i64,)> = query.build_query_as().fetch_all(conn).await?;
    if found.len() == ids.len() {
        Ok(())
    } else {
        Err(StorageError::NotFound)
    }
}

async fn ensure_group(conn: &mut Conn, account: AccountId, id: MonitorGroupId) -> Result<()> {
    sqlx::query("SELECT 1 FROM monitor_groups WHERE id = $1 AND account_id = $2")
        .bind(sql_id(id.get()))
        .bind(sql_id(account.get()))
        .fetch_optional(conn)
        .await?
        .map(|_| ())
        .ok_or(StorageError::NotFound)
}

async fn ensure_tag(conn: &mut Conn, account: AccountId, id: TagId) -> Result<()> {
    sqlx::query("SELECT 1 FROM tags WHERE id = $1 AND account_id = $2")
        .bind(sql_id(id.get()))
        .bind(sql_id(account.get()))
        .fetch_optional(conn)
        .await?
        .map(|_| ())
        .ok_or(StorageError::NotFound)
}

async fn count_in(conn: &mut Conn, table: &'static str, account: AccountId) -> Result<u32> {
    // `table` is one of two fixed names.
    let sql = match table {
        "tags" => "SELECT COUNT(*) FROM tags WHERE account_id = $1",
        _ => "SELECT COUNT(*) FROM monitor_groups WHERE account_id = $1",
    };
    let (n,): (i64,) = sqlx::query_as(sql)
        .bind(sql_id(account.get()))
        .fetch_one(conn)
        .await?;
    Ok(u32::try_from(n).unwrap_or(u32::MAX))
}

pub(super) async fn create_group(
    conn: &mut Conn,
    account: AccountId,
    name: &str,
    now: Timestamp,
) -> Result<MonitorGroup> {
    let (name, key) = label(name)?;
    if count_in(conn, "monitor_groups", account).await? >= MAX_LABELS {
        return Err(StorageError::Invalid("an account has at most 500 groups"));
    }
    let row: GroupRow = sqlx::query_as(concat!(
        "INSERT INTO monitor_groups (account_id, name, name_key, position, created_at, updated_at) \
         VALUES ($1, $2, $3, (SELECT COALESCE(MAX(position) + 1, 0) FROM monitor_groups \
         WHERE account_id = $1), $4, $4) RETURNING ",
        group_columns!()
    ))
    .bind(sql_id(account.get()))
    .bind(name)
    .bind(key)
    .bind(ms(now))
    .fetch_one(conn)
    .await?;
    Ok(row.into())
}

pub(super) async fn groups(pool: &Pool, account: AccountId) -> Result<Vec<MonitorGroup>> {
    let rows: Vec<GroupRow> = sqlx::query_as(concat!(
        "SELECT ",
        group_columns!(),
        " FROM monitor_groups WHERE account_id = $1 ORDER BY position, id"
    ))
    .bind(sql_id(account.get()))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(MonitorGroup::from).collect())
}

pub(super) async fn rename_group(
    pool: &Pool,
    account: AccountId,
    id: MonitorGroupId,
    name: &str,
    now: Timestamp,
) -> Result<MonitorGroup> {
    let (name, key) = label(name)?;
    let row: GroupRow = sqlx::query_as(concat!(
        "UPDATE monitor_groups SET name = $1, name_key = $2, updated_at = $3 \
         WHERE id = $4 AND account_id = $5 RETURNING ",
        group_columns!()
    ))
    .bind(name)
    .bind(key)
    .bind(ms(now))
    .bind(sql_id(id.get()))
    .bind(sql_id(account.get()))
    .fetch_one(pool)
    .await?;
    Ok(row.into())
}

/// Run in a transaction.
pub(super) async fn reorder_groups(
    conn: &mut Conn,
    account: AccountId,
    order: &[MonitorGroupId],
    now: Timestamp,
) -> Result<()> {
    let mut seen = BTreeSet::new();
    if !order.iter().all(|id| seen.insert(*id)) {
        return Err(StorageError::Invalid("a group is listed twice"));
    }
    let current: Vec<(i64,)> =
        sqlx::query_as("SELECT id FROM monitor_groups WHERE account_id = $1 ORDER BY position, id")
            .bind(sql_id(account.get()))
            .fetch_all(&mut *conn)
            .await?;
    let current: Vec<i64> = current.into_iter().map(|(id,)| id).collect();
    let listed: Vec<i64> = order.iter().map(|id| sql_id(id.get())).collect();
    if !listed.iter().all(|id| current.contains(id)) {
        return Err(StorageError::NotFound);
    }
    let rest = current.iter().filter(|id| !listed.contains(id));
    for (position, id) in (0_i64..).zip(listed.iter().chain(rest)) {
        sqlx::query("UPDATE monitor_groups SET position = $1, updated_at = $2 WHERE id = $3")
            .bind(position)
            .bind(ms(now))
            .bind(*id)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

pub(super) async fn delete_group(
    pool: &Pool,
    account: AccountId,
    id: MonitorGroupId,
) -> Result<()> {
    let done = sqlx::query("DELETE FROM monitor_groups WHERE id = $1 AND account_id = $2")
        .bind(sql_id(id.get()))
        .bind(sql_id(account.get()))
        .execute(pool)
        .await?;
    one(done.rows_affected())
}

/// Run in a transaction.
pub(super) async fn set_monitors_group(
    conn: &mut Conn,
    account: AccountId,
    monitors: &[MonitorId],
    group: Option<MonitorGroupId>,
    now: Timestamp,
) -> Result<()> {
    let ids = distinct(monitors)?;
    if let Some(group) = group {
        ensure_group(&mut *conn, account, group).await?;
    }
    if ids.is_empty() {
        return Ok(());
    }
    lock_monitors(&mut *conn, account, &ids, LOCK_TO_UPDATE).await?;
    let mut query = QueryBuilder::<Db>::new("UPDATE monitors SET group_id = ");
    query.push_bind(group.map(|g| sql_id(g.get())));
    query.push(", updated_at = ");
    query.push_bind(ms(now));
    query.push(" WHERE account_id = ");
    query.push_bind(sql_id(account.get()));
    query.push(" AND id IN ");
    push_ids(&mut query, &ids);
    let done = query.build().execute(conn).await?;
    if usize::try_from(done.rows_affected()).ok() == Some(ids.len()) {
        Ok(())
    } else {
        Err(StorageError::NotFound)
    }
}

pub(super) async fn create_tag(
    conn: &mut Conn,
    account: AccountId,
    name: &str,
    now: Timestamp,
) -> Result<Tag> {
    let (name, key) = label(name)?;
    if count_in(conn, "tags", account).await? >= MAX_LABELS {
        return Err(StorageError::Invalid("an account has at most 500 tags"));
    }
    let row: TagRow = sqlx::query_as(
        "INSERT INTO tags (account_id, name, name_key, created_at) VALUES ($1, $2, $3, $4) \
         RETURNING id, account_id, name, created_at",
    )
    .bind(sql_id(account.get()))
    .bind(name)
    .bind(key)
    .bind(ms(now))
    .fetch_one(conn)
    .await?;
    Ok(row.into())
}

pub(super) async fn tags(pool: &Pool, account: AccountId) -> Result<Vec<Tag>> {
    let rows: Vec<TagRow> = sqlx::query_as(
        "SELECT id, account_id, name, created_at FROM tags WHERE account_id = $1 \
         ORDER BY name_key, id",
    )
    .bind(sql_id(account.get()))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(Tag::from).collect())
}

pub(super) async fn rename_tag(
    pool: &Pool,
    account: AccountId,
    id: TagId,
    name: &str,
) -> Result<Tag> {
    let (name, key) = label(name)?;
    let row: TagRow = sqlx::query_as(
        "UPDATE tags SET name = $1, name_key = $2 WHERE id = $3 AND account_id = $4 \
         RETURNING id, account_id, name, created_at",
    )
    .bind(name)
    .bind(key)
    .bind(sql_id(id.get()))
    .bind(sql_id(account.get()))
    .fetch_one(pool)
    .await?;
    Ok(row.into())
}

pub(super) async fn delete_tag(pool: &Pool, account: AccountId, id: TagId) -> Result<()> {
    let done = sqlx::query("DELETE FROM tags WHERE id = $1 AND account_id = $2")
        .bind(sql_id(id.get()))
        .bind(sql_id(account.get()))
        .execute(pool)
        .await?;
    one(done.rows_affected())
}

pub(super) async fn monitor_tags(
    pool: &Pool,
    account: AccountId,
) -> Result<Vec<(MonitorId, TagId)>> {
    let rows: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT mt.monitor_id, mt.tag_id FROM monitor_tags mt \
         JOIN monitors m ON m.id = mt.monitor_id WHERE m.account_id = $1 \
         ORDER BY mt.monitor_id, mt.tag_id",
    )
    .bind(sql_id(account.get()))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(m, t)| (MonitorId(id_from(m)), TagId(id_from(t))))
        .collect())
}

/// Run in a transaction.
pub(super) async fn set_monitor_tags(
    conn: &mut Conn,
    account: AccountId,
    monitor: MonitorId,
    tags: &[TagId],
) -> Result<()> {
    super::ensure_monitor(&mut *conn, account, monitor).await?;
    let tags: BTreeSet<TagId> = tags.iter().copied().collect();
    if tags.len() > MAX_LABELS as usize {
        return Err(StorageError::Invalid("too many tags"));
    }
    for tag in &tags {
        ensure_tag(&mut *conn, account, *tag).await?;
    }
    sqlx::query("DELETE FROM monitor_tags WHERE monitor_id = $1")
        .bind(sql_id(monitor.get()))
        .execute(&mut *conn)
        .await?;
    for tag in tags {
        sqlx::query("INSERT INTO monitor_tags (monitor_id, tag_id) VALUES ($1, $2)")
            .bind(sql_id(monitor.get()))
            .bind(sql_id(tag.get()))
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Adds (`add`) or removes a tag on monitors. Run in a transaction.
pub(super) async fn tag_monitors(
    conn: &mut Conn,
    account: AccountId,
    monitors: &[MonitorId],
    tag: TagId,
    add: bool,
) -> Result<()> {
    let ids = distinct(monitors)?;
    ensure_tag(&mut *conn, account, tag).await?;
    if ids.is_empty() {
        return Ok(());
    }
    lock_monitors(&mut *conn, account, &ids, LOCK_TO_SHARE).await?;
    let mut query = if add {
        let mut q =
            QueryBuilder::<Db>::new("INSERT INTO monitor_tags (monitor_id, tag_id) SELECT id, ");
        q.push_bind(sql_id(tag.get()));
        q.push(" FROM monitors WHERE id IN ");
        push_ids(&mut q, &ids);
        q.push(" ON CONFLICT (monitor_id, tag_id) DO NOTHING");
        q
    } else {
        let mut q = QueryBuilder::<Db>::new("DELETE FROM monitor_tags WHERE tag_id = ");
        q.push_bind(sql_id(tag.get()));
        q.push(" AND monitor_id IN ");
        push_ids(&mut q, &ids);
        q
    };
    query.build().execute(conn).await?;
    Ok(())
}

/// Run in a transaction.
pub(super) async fn set_monitors_paused(
    conn: &mut Conn,
    account: AccountId,
    monitors: &[MonitorId],
    paused: bool,
    now: Timestamp,
) -> Result<Vec<MonitorId>> {
    let ids = distinct(monitors)?;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    lock_monitors(&mut *conn, account, &ids, LOCK_TO_UPDATE).await?;
    let mut query = QueryBuilder::<Db>::new("UPDATE monitors SET paused = ");
    query.push_bind(paused);
    query.push(", updated_at = ");
    query.push_bind(ms(now));
    query.push(" WHERE paused <> ");
    query.push_bind(paused);
    query.push(" AND account_id = ");
    query.push_bind(sql_id(account.get()));
    query.push(" AND id IN ");
    push_ids(&mut query, &ids);
    query.push(" RETURNING id");
    let rows: Vec<(i64,)> = query.build_query_as().fetch_all(conn).await?;
    let mut changed: Vec<MonitorId> = rows
        .into_iter()
        .map(|(id,)| MonitorId(id_from(id)))
        .collect();
    changed.sort();
    Ok(changed)
}

/// Run in a transaction. `begun` is whether the monitors' results are gone
/// already: then one that somebody else deleted meanwhile must not keep the
/// others, or they would stay without their history.
pub(super) async fn delete_monitors(
    conn: &mut Conn,
    account: AccountId,
    monitors: &[MonitorId],
    begun: bool,
) -> Result<()> {
    let ids = distinct(monitors)?;
    if ids.is_empty() {
        return Ok(());
    }
    if !begun {
        lock_monitors(&mut *conn, account, &ids, LOCK_TO_DELETE).await?;
    }
    let mut query = QueryBuilder::<Db>::new("DELETE FROM monitors WHERE account_id = ");
    query.push_bind(sql_id(account.get()));
    query.push(" AND id IN ");
    push_ids(&mut query, &ids);
    let done = query.build().execute(conn).await?;
    if begun || usize::try_from(done.rows_affected()).ok() == Some(ids.len()) {
        Ok(())
    } else {
        Err(StorageError::NotFound)
    }
}
