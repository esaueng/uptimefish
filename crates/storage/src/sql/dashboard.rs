//! Batched dashboard figures, status-page buckets and search.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Duration;

use sqlx::{FromRow, QueryBuilder};
use uptimefish_core::{MonitorId, Timestamp};

use super::groups::{MAX_BULK, push_ids};
use super::{Conn, Db, id_from, ms, sql_id, time};
use crate::calendar::{DAY_MS, HOUR_MS, floor_to};
use crate::dashboard::{
    CheckStatus, MAX_BUCKETS_PER_MONITOR, MAX_RECENT_CHECKS, MAX_SEARCH_RESULTS, MonitorSummary,
    RecentCheck, RollupBucket, SearchHit, like_pattern,
};
use crate::error::{Result, StorageError};
use crate::id::{AccountId, IncidentId, MaintenanceId, MonitorGroupId, StatusPageId};
use crate::results::Uptime;

/// Longest search query, in bytes.
pub(super) const MAX_QUERY_BYTES: usize = 200;

/// A monitor's rollups summed over the last day, or over the 29 before it.
#[derive(FromRow)]
struct WindowRow {
    monitor_id: i64,
    last_day: bool,
    checks: i64,
    up_count: i64,
    latency_sum: i64,
}

#[derive(Default)]
struct WindowTotals {
    checks_24h: i64,
    up_24h: i64,
    latency_sum_24h: i64,
    checks_30d: i64,
    up_30d: i64,
}

#[derive(FromRow)]
struct RecentRow {
    monitor_id: i64,
    started_at: i64,
    elapsed_ms: i64,
    up: bool,
    maintenance: bool,
}

fn uptime(checks: i64, up: i64) -> Uptime {
    Uptime {
        checks: u64::try_from(checks).unwrap_or(0),
        up: u64::try_from(up).unwrap_or(0),
    }
}

fn millis(ms: i64) -> Duration {
    Duration::from_millis(u64::try_from(ms).unwrap_or(0))
}

pub(super) async fn summaries(
    conn: &mut Conn,
    account: AccountId,
    recent: u32,
    now: Timestamp,
) -> Result<Vec<MonitorSummary>> {
    if recent > MAX_RECENT_CHECKS {
        return Err(StorageError::Invalid("at most 200 recent checks"));
    }
    let account = sql_id(account.get());
    let now = ms(now);
    let hour = floor_to(now, HOUR_MS);

    let monitors: Vec<(i64, i64)> =
        sqlx::query_as("SELECT id, interval_secs FROM monitors WHERE account_id = $1 ORDER BY id")
            .bind(account)
            .fetch_all(&mut *conn)
            .await?;

    // Whole-hour rollups: the current hour and the 23 (or 719) before it.
    // The last day and the days before it are summed apart: testing each
    // row for both windows in one pass takes half as long again.
    let rows: Vec<WindowRow> = sqlx::query_as(
        "SELECT r.monitor_id, TRUE AS last_day, \
         COALESCE(CAST(SUM(r.checks) AS BIGINT), 0) AS checks, \
         COALESCE(CAST(SUM(r.up) AS BIGINT), 0) AS up_count, \
         COALESCE(CAST(SUM(r.latency_sum_ms) AS BIGINT), 0) AS latency_sum \
         FROM monitors m JOIN check_rollups r ON r.monitor_id = m.id \
         WHERE m.account_id = $1 AND r.hour_start >= $3 AND r.hour_start <= $4 \
         GROUP BY r.monitor_id \
         UNION ALL \
         SELECT r.monitor_id, FALSE, \
         COALESCE(CAST(SUM(r.checks) AS BIGINT), 0), \
         COALESCE(CAST(SUM(r.up) AS BIGINT), 0), CAST(0 AS BIGINT) \
         FROM monitors m JOIN check_rollups r ON r.monitor_id = m.id \
         WHERE m.account_id = $1 AND r.hour_start >= $2 AND r.hour_start < $3 \
         GROUP BY r.monitor_id",
    )
    .bind(account)
    .bind(hour - 719 * HOUR_MS)
    .bind(hour - 23 * HOUR_MS)
    .bind(hour)
    .fetch_all(&mut *conn)
    .await?;
    let mut totals: HashMap<i64, WindowTotals> = HashMap::with_capacity(monitors.len());
    for row in rows {
        let total = totals.entry(row.monitor_id).or_default();
        if row.last_day {
            total.checks_24h = row.checks;
            total.up_24h = row.up_count;
            total.latency_sum_24h = row.latency_sum;
        }
        total.checks_30d += row.checks;
        total.up_30d += row.up_count;
    }

    // The latest checks, from the last `recent` intervals of each monitor,
    // so the scan stays a short index range per monitor. Monitors are read
    // together with those of the same interval, by id and planned anew each
    // time: with a range worked out per row, or a plan made without knowing
    // the ids and times, Postgres may read every result there is.
    let mut strips: HashMap<i64, Vec<RecentCheck>> = HashMap::new();
    let mut by_interval: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    if recent > 0 {
        for &(id, interval) in &monitors {
            by_interval.entry(interval).or_default().push(id);
        }
    }
    for (interval, ids) in &by_interval {
        for ids in ids.chunks(MAX_BULK) {
            let mut query = QueryBuilder::<Db>::new(
                "SELECT monitor_id, started_at, elapsed_ms, up, maintenance FROM (\
                 SELECT monitor_id, started_at, elapsed_ms, up, maintenance, id, \
                 ROW_NUMBER() OVER (PARTITION BY monitor_id ORDER BY started_at DESC, id DESC) \
                     AS rn \
                 FROM check_results WHERE started_at >= ",
            );
            query.push_bind(now.saturating_sub(interval * i64::from(recent) * 1000));
            query.push(" AND started_at <= ");
            query.push_bind(now);
            query.push(" AND monitor_id IN ");
            push_ids(&mut query, ids);
            query.push(") AS t WHERE rn <= ");
            query.push_bind(i64::from(recent));
            query.push(" ORDER BY monitor_id, started_at, id");
            let rows: Vec<RecentRow> = query
                .build_query_as()
                .persistent(false)
                .fetch_all(&mut *conn)
                .await?;
            for row in rows {
                let status = match (row.maintenance, row.up) {
                    (true, _) => CheckStatus::Maintenance,
                    (false, true) => CheckStatus::Up,
                    (false, false) => CheckStatus::Down,
                };
                strips.entry(row.monitor_id).or_default().push(RecentCheck {
                    at: time(row.started_at),
                    status,
                    latency: millis(row.elapsed_ms),
                });
            }
        }
    }

    let alerting: Vec<(i64,)> = sqlx::query_as(
        "SELECT DISTINCT mc.monitor_id FROM monitor_channels mc \
         JOIN channels c ON c.id = mc.channel_id JOIN monitors m ON m.id = mc.monitor_id \
         WHERE m.account_id = $1 AND c.enabled = TRUE",
    )
    .bind(account)
    .fetch_all(&mut *conn)
    .await?;
    let alerting: HashSet<i64> = alerting.into_iter().map(|(id,)| id).collect();

    Ok(monitors
        .into_iter()
        .map(|(id, _)| {
            let t = totals.remove(&id);
            let (u24, u30, latency) = match t {
                Some(t) => (
                    uptime(t.checks_24h, t.up_24h),
                    uptime(t.checks_30d, t.up_30d),
                    (t.up_24h > 0).then(|| millis(t.latency_sum_24h / t.up_24h)),
                ),
                None => (Uptime::default(), Uptime::default(), None),
            };
            MonitorSummary {
                monitor: MonitorId(id_from(id)),
                uptime_24h: u24,
                uptime_30d: u30,
                latency_avg_24h: latency,
                recent: strips.remove(&id).unwrap_or_default(),
                alerts_enabled: alerting.contains(&id),
            }
        })
        .collect())
}

#[derive(FromRow)]
struct BucketRow {
    monitor_id: i64,
    k: i64,
    checks: i64,
    up_count: i64,
    maintenance: i64,
}

/// `count` buckets of `width` for each listed monitor of the account,
/// ending with the one containing `now`.
pub(super) async fn buckets(
    conn: &mut Conn,
    account: AccountId,
    monitors: &[MonitorId],
    count: u32,
    width: i64,
    now: Timestamp,
) -> Result<Vec<(MonitorId, Vec<RollupBucket>)>> {
    if count == 0 || count > MAX_BUCKETS_PER_MONITOR {
        return Err(StorageError::Invalid("between 1 and 400 buckets"));
    }
    if monitors.len() > super::groups::MAX_BULK {
        return Err(StorageError::Invalid("at most 1000 monitors at once"));
    }
    let mut order = Vec::new();
    let mut seen = BTreeSet::new();
    for id in monitors {
        if seen.insert(sql_id(id.get())) {
            order.push(sql_id(id.get()));
        }
    }
    if order.is_empty() {
        return Ok(Vec::new());
    }
    let sorted: Vec<i64> = seen.into_iter().collect();
    let mut query = QueryBuilder::<Db>::new("SELECT id FROM monitors WHERE account_id = ");
    query.push_bind(sql_id(account.get()));
    query.push(" AND id IN ");
    push_ids(&mut query, &sorted);
    let owned: Vec<(i64,)> = query.build_query_as().fetch_all(&mut *conn).await?;
    let owned: Vec<i64> = owned.into_iter().map(|(id,)| id).collect();
    if owned.is_empty() {
        return Ok(Vec::new());
    }

    let last = floor_to(ms(now), width);
    let first = last - (i64::from(count) - 1) * width;
    let mut query = QueryBuilder::<Db>::new("SELECT monitor_id, (hour_start - ");
    query.push_bind(first);
    query.push(") / ");
    query.push_bind(width);
    query.push(
        " AS k, COALESCE(CAST(SUM(checks) AS BIGINT), 0) AS checks, \
         COALESCE(CAST(SUM(up) AS BIGINT), 0) AS up_count, \
         COALESCE(CAST(SUM(maintenance_checks) AS BIGINT), 0) AS maintenance \
         FROM check_rollups WHERE hour_start >= ",
    );
    query.push_bind(first);
    query.push(" AND hour_start < ");
    query.push_bind(last + width);
    query.push(" AND monitor_id IN ");
    push_ids(&mut query, &owned);
    query.push(" GROUP BY monitor_id, k");
    let rows: Vec<BucketRow> = query.build_query_as().fetch_all(&mut *conn).await?;

    let empty: Vec<RollupBucket> = (0..i64::from(count))
        .map(|k| RollupBucket {
            start: time(first + k * width),
            uptime: Uptime::default(),
            maintenance: 0,
        })
        .collect();
    let mut by_monitor: HashMap<i64, Vec<RollupBucket>> =
        owned.iter().map(|&id| (id, empty.clone())).collect();
    for row in rows {
        let bucket = by_monitor
            .get_mut(&row.monitor_id)
            .and_then(|b| usize::try_from(row.k).ok().and_then(|k| b.get_mut(k)));
        if let Some(bucket) = bucket {
            bucket.uptime = uptime(row.checks, row.up_count);
            bucket.maintenance = u64::try_from(row.maintenance).unwrap_or(0);
        }
    }
    Ok(order
        .into_iter()
        .filter_map(|id| {
            by_monitor
                .remove(&id)
                .map(|buckets| (MonitorId(id_from(id)), buckets))
        })
        .collect())
}

pub(super) const HOURLY: i64 = HOUR_MS;
pub(super) const DAILY: i64 = DAY_MS;

pub(super) async fn search(
    conn: &mut Conn,
    account: AccountId,
    text: &str,
    limit: u32,
) -> Result<Vec<SearchHit>> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(Vec::new());
    }
    if text.len() > MAX_QUERY_BYTES {
        return Err(StorageError::Invalid("the search is too long"));
    }
    if limit == 0 || limit > MAX_SEARCH_RESULTS {
        return Err(StorageError::Invalid("the limit must be between 1 and 100"));
    }
    let account = sql_id(account.get());
    let pattern = like_pattern(text);
    let limit = i64::from(limit);
    let mut hits = Vec::new();

    let monitors: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, name FROM monitors WHERE account_id = $1 AND LOWER(name) LIKE $2 ESCAPE '\\' \
         ORDER BY LOWER(name), id LIMIT $3",
    )
    .bind(account)
    .bind(&pattern)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await?;
    hits.extend(
        monitors
            .into_iter()
            .map(|(id, name)| SearchHit::monitor(MonitorId(id_from(id)), name)),
    );

    let groups: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, name FROM monitor_groups WHERE account_id = $1 \
         AND name_key LIKE $2 ESCAPE '\\' ORDER BY name_key, id LIMIT $3",
    )
    .bind(account)
    .bind(&pattern)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await?;
    hits.extend(
        groups
            .into_iter()
            .map(|(id, name)| SearchHit::group(MonitorGroupId(id_from(id)), name)),
    );

    let pages: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT id, title, slug FROM status_pages WHERE account_id = $1 \
         AND (LOWER(title) LIKE $2 ESCAPE '\\' OR slug LIKE $2 ESCAPE '\\') \
         ORDER BY LOWER(title), id LIMIT $3",
    )
    .bind(account)
    .bind(&pattern)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await?;
    hits.extend(
        pages
            .into_iter()
            .map(|(id, title, slug)| SearchHit::page(StatusPageId(id_from(id)), title, slug)),
    );

    let windows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, title FROM maintenance_windows WHERE account_id = $1 \
         AND LOWER(title) LIKE $2 ESCAPE '\\' ORDER BY starts_at DESC, id DESC LIMIT $3",
    )
    .bind(account)
    .bind(&pattern)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await?;
    hits.extend(
        windows
            .into_iter()
            .map(|(id, title)| SearchHit::maintenance(MaintenanceId(id_from(id)), title)),
    );

    let incidents: Vec<(i64, String, i64)> = sqlx::query_as(
        "SELECT i.id, m.name, i.started_at FROM incidents i JOIN monitors m ON m.id = i.monitor_id \
         WHERE m.account_id = $1 AND LOWER(m.name) LIKE $2 ESCAPE '\\' \
         ORDER BY i.started_at DESC, i.id DESC LIMIT $3",
    )
    .bind(account)
    .bind(&pattern)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await?;
    hits.extend(incidents.into_iter().map(|(id, name, started)| {
        SearchHit::incident(IncidentId(id_from(id)), name, time(started))
    }));
    Ok(hits)
}
