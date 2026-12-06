//! Check results, hourly rollups and the aggregates built on them.

use std::time::Duration;

use sqlx::FromRow;
use sqlx::types::Json;
use uptimeworker_core::{CheckResult, Failure, LocationId, MonitorId, Outcome, Timestamp};

use super::{Conn, Pool, id_from, ms, sql_id, time};
use crate::calendar::{DAY_MS, HOUR_MS, ceil_to, floor_to};
use crate::error::{Result, StorageError};
use crate::results::{Totals, bucket_width, daily_window, uses_rollups};
use crate::{Bucket, DayUptime, Page, TimeRange, Uptime};

/// Inserts one result, unless its monitor is gone, and adds it to its hour's
/// rollup.
pub(super) async fn append(conn: &mut Conn, result: &CheckResult) -> Result<()> {
    let monitor = sql_id(result.monitor.get());
    let started_at = ms(result.started_at);
    let elapsed = i64::try_from(result.elapsed.as_millis()).unwrap_or(i64::MAX);
    let (up, status, failure) = match &result.outcome {
        Outcome::Up { status } => (true, status.map(i64::from), None),
        Outcome::Down { failure } => (false, None, Some(Json(failure))),
    };
    let inserted = sqlx::query(
        "INSERT INTO check_results \
         (monitor_id, location_id, started_at, elapsed_ms, up, status_code, failure) \
         SELECT $1, $2, $3, $4, $5, $6, $7 WHERE EXISTS (SELECT 1 FROM monitors WHERE id = $1)",
    )
    .bind(monitor)
    .bind(sql_id(result.location.get()))
    .bind(started_at)
    .bind(elapsed)
    .bind(up)
    .bind(status)
    .bind(failure)
    .execute(&mut *conn)
    .await?;
    if inserted.rows_affected() == 0 {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO check_rollups \
         (monitor_id, hour_start, checks, up, latency_sum_ms, latency_max_ms) \
         VALUES ($1, $2, 1, $3, $4, $5) \
         ON CONFLICT (monitor_id, hour_start) DO UPDATE SET \
         checks = check_rollups.checks + 1, \
         up = check_rollups.up + excluded.up, \
         latency_sum_ms = check_rollups.latency_sum_ms + excluded.latency_sum_ms, \
         latency_max_ms = CASE \
             WHEN check_rollups.latency_max_ms IS NULL \
                 OR excluded.latency_max_ms > check_rollups.latency_max_ms \
             THEN excluded.latency_max_ms ELSE check_rollups.latency_max_ms END",
    )
    .bind(monitor)
    .bind(floor_to(started_at, HOUR_MS))
    .bind(i64::from(up))
    .bind(if up { elapsed } else { 0 })
    .bind(up.then_some(elapsed))
    .execute(conn)
    .await?;
    Ok(())
}

#[derive(FromRow)]
struct ResultRow {
    monitor_id: i64,
    location_id: i64,
    started_at: i64,
    elapsed_ms: i64,
    up: bool,
    status_code: Option<i64>,
    failure: Option<Json<Failure>>,
}

impl ResultRow {
    fn into_result(self) -> Result<CheckResult> {
        let outcome = if self.up {
            Outcome::Up {
                status: self
                    .status_code
                    .map(u16::try_from)
                    .transpose()
                    .map_err(|_| StorageError::bad_value("status code"))?,
            }
        } else {
            Outcome::Down {
                failure: self.failure.ok_or(StorageError::bad_value("failure"))?.0,
            }
        };
        Ok(CheckResult {
            monitor: MonitorId(id_from(self.monitor_id)),
            location: LocationId(id_from(self.location_id)),
            started_at: time(self.started_at),
            elapsed: Duration::from_millis(u64::try_from(self.elapsed_ms).unwrap_or(0)),
            outcome,
        })
    }
}

pub(super) async fn list(
    conn: &mut Conn,
    monitor: MonitorId,
    range: TimeRange,
    page: Page,
) -> Result<Vec<CheckResult>> {
    let (limit, offset) = page.sql();
    let rows: Vec<ResultRow> = sqlx::query_as(
        "SELECT monitor_id, location_id, started_at, elapsed_ms, up, status_code, failure \
         FROM check_results WHERE monitor_id = $1 AND started_at >= $2 AND started_at < $3 \
         ORDER BY started_at DESC, id DESC LIMIT $4 OFFSET $5",
    )
    .bind(sql_id(monitor.get()))
    .bind(ms(range.from))
    .bind(ms(range.to))
    .bind(limit)
    .bind(offset)
    .fetch_all(conn)
    .await?;
    rows.into_iter().map(ResultRow::into_result).collect()
}

/// Aggregate columns, optionally keyed by bucket number `k`.
#[derive(FromRow)]
struct TotalsRow {
    #[sqlx(default)]
    k: i64,
    checks: i64,
    up_count: i64,
    latency_sum: i64,
    latency_max: Option<i64>,
}

impl TotalsRow {
    fn totals(&self) -> Totals {
        Totals {
            checks: self.checks,
            up: self.up_count,
            latency_sum: self.latency_sum,
            latency_max: self.latency_max,
        }
    }
}

macro_rules! raw_totals {
    () => {
        "COUNT(*) AS checks, \
         COALESCE(CAST(SUM(CASE WHEN up THEN 1 ELSE 0 END) AS BIGINT), 0) AS up_count, \
         COALESCE(CAST(SUM(CASE WHEN up THEN elapsed_ms ELSE 0 END) AS BIGINT), 0) AS latency_sum, \
         MAX(CASE WHEN up THEN elapsed_ms END) AS latency_max"
    };
}

macro_rules! rollup_totals {
    () => {
        "COALESCE(CAST(SUM(checks) AS BIGINT), 0) AS checks, \
         COALESCE(CAST(SUM(up) AS BIGINT), 0) AS up_count, \
         COALESCE(CAST(SUM(latency_sum_ms) AS BIGINT), 0) AS latency_sum, \
         MAX(latency_max_ms) AS latency_max"
    };
}

async fn raw_between(conn: &mut Conn, monitor: i64, from: i64, to: i64) -> Result<Totals> {
    if from >= to {
        return Ok(Totals::default());
    }
    let row: TotalsRow = sqlx::query_as(concat!(
        "SELECT ",
        raw_totals!(),
        " FROM check_results WHERE monitor_id = $1 AND started_at >= $2 AND started_at < $3"
    ))
    .bind(monitor)
    .bind(from)
    .bind(to)
    .fetch_one(conn)
    .await?;
    Ok(row.totals())
}

async fn rollups_between(conn: &mut Conn, monitor: i64, from: i64, to: i64) -> Result<Totals> {
    let row: TotalsRow = sqlx::query_as(concat!(
        "SELECT ",
        rollup_totals!(),
        " FROM check_rollups WHERE monitor_id = $1 AND hour_start >= $2 AND hour_start < $3"
    ))
    .bind(monitor)
    .bind(from)
    .bind(to)
    .fetch_one(conn)
    .await?;
    Ok(row.totals())
}

/// Whole hours from rollups, partial hours at the ends from raw rows.
pub(super) async fn uptime(
    conn: &mut Conn,
    monitor: MonitorId,
    range: TimeRange,
) -> Result<Uptime> {
    let monitor = sql_id(monitor.get());
    let (from, to) = (ms(range.from), ms(range.to));
    let (first_hour, last_hour) = (ceil_to(from, HOUR_MS), floor_to(to, HOUR_MS));
    if first_hour >= last_hour {
        return Ok(raw_between(conn, monitor, from, to).await?.uptime());
    }
    let whole = rollups_between(&mut *conn, monitor, first_hour, last_hour).await?;
    let head = raw_between(&mut *conn, monitor, from, first_hour).await?;
    let tail = raw_between(conn, monitor, last_hour, to).await?;
    Ok(Uptime {
        checks: [whole, head, tail].iter().map(|t| t.uptime().checks).sum(),
        up: [whole, head, tail].iter().map(|t| t.uptime().up).sum(),
    })
}

pub(super) async fn series(
    conn: &mut Conn,
    monitor: MonitorId,
    range: TimeRange,
    width: Duration,
) -> Result<Vec<Bucket>> {
    let width = bucket_width(range, width)?;
    let (from, to) = (ms(range.from), ms(range.to));
    let origin = floor_to(from, width);
    let query = if uses_rollups(width) {
        sqlx::query_as(concat!(
            "SELECT (hour_start - $4) / $5 AS k, ",
            rollup_totals!(),
            " FROM check_rollups WHERE monitor_id = $1 AND hour_start >= $2 AND hour_start < $3 \
             GROUP BY k ORDER BY k"
        ))
        .bind(sql_id(monitor.get()))
        .bind(floor_to(from, HOUR_MS))
    } else {
        sqlx::query_as(concat!(
            "SELECT (started_at - $4) / $5 AS k, ",
            raw_totals!(),
            " FROM check_results WHERE monitor_id = $1 AND started_at >= $2 AND started_at < $3 \
             GROUP BY k ORDER BY k"
        ))
        .bind(sql_id(monitor.get()))
        .bind(from)
    };
    let rows: Vec<TotalsRow> = query
        .bind(to)
        .bind(origin)
        .bind(width)
        .fetch_all(conn)
        .await?;
    Ok(rows
        .iter()
        .map(|row| row.totals().bucket(origin + row.k * width))
        .collect())
}

pub(super) async fn daily(
    conn: &mut Conn,
    monitor: MonitorId,
    days: u32,
    now: Timestamp,
) -> Result<Vec<DayUptime>> {
    let (first, end) = daily_window(days, now)?;
    let rows: Vec<TotalsRow> = sqlx::query_as(concat!(
        "SELECT (hour_start - $2) / $4 AS k, ",
        rollup_totals!(),
        " FROM check_rollups WHERE monitor_id = $1 AND hour_start >= $2 AND hour_start < $3 \
         GROUP BY k"
    ))
    .bind(sql_id(monitor.get()))
    .bind(first)
    .bind(end)
    .bind(DAY_MS)
    .fetch_all(conn)
    .await?;
    let mut out: Vec<DayUptime> = (0..i64::from(days))
        .map(|k| DayUptime {
            day: time(first + k * DAY_MS),
            uptime: Uptime::default(),
        })
        .collect();
    for row in rows {
        if let Some(day) = usize::try_from(row.k).ok().and_then(|k| out.get_mut(k)) {
            day.uptime = row.totals().uptime();
        }
    }
    Ok(out)
}

pub(super) async fn prune_results(pool: &Pool, before: Timestamp) -> Result<u64> {
    let done = sqlx::query("DELETE FROM check_results WHERE started_at < $1")
        .bind(ms(before))
        .execute(pool)
        .await?;
    Ok(done.rows_affected())
}

pub(super) async fn prune_rollups(pool: &Pool, before: Timestamp) -> Result<u64> {
    let done = sqlx::query("DELETE FROM check_rollups WHERE hour_start < $1")
        .bind(ms(before))
        .execute(pool)
        .await?;
    Ok(done.rows_affected())
}
