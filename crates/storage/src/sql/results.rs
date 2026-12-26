//! Check results, hourly rollups and the aggregates built on them.

use std::time::Duration;

use sqlx::FromRow;
use sqlx::types::Json;
use uptimefish_core::schedule::slot_start;
use uptimefish_core::{CheckResult, Failure, Interval, LocationId, MonitorId, Outcome, Timestamp};

use super::{
    Conn, LOCK_AGENT_RESULTS, LOCK_MONITOR_LOCATION, PRUNE_IN_SLICES, PRUNE_RESULTS, PRUNE_ROLLUPS,
    Pool, SHARE_MONITOR, id_from, ms, sql_id, time,
};
use crate::calendar::{DAY_MS, HOUR_MS, ceil_to, floor_to};
use crate::error::{ConflictKind, Result, StorageError};
use crate::results::{Totals, bucket_width, daily_window, uses_rollups};
use crate::{Bucket, DayUptime, Page, TimeRange, Uptime};

/// Locks the monitor for a write that goes with an agent's result and
/// checks that it still runs from `agent`, so the write commits only while
/// it does: a move waits for the lock until the transaction ends. `false`
/// if the monitor is gone, `Conflict(NotAssigned)` if it runs elsewhere.
pub(super) async fn lock_assigned(
    conn: &mut Conn,
    monitor: MonitorId,
    agent: LocationId,
) -> Result<bool> {
    let location: Option<Option<i64>> = sqlx::query_scalar(LOCK_MONITOR_LOCATION)
        .bind(sql_id(monitor.get()))
        .fetch_optional(&mut *conn)
        .await?;
    match location {
        None => Ok(false),
        Some(Some(location)) if location == sql_id(agent.get()) => Ok(true),
        Some(_) => Err(StorageError::Conflict(ConflictKind::NotAssigned)),
    }
}

/// What a result adds to the figures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Counts {
    /// A check of the schedule: uptime and latency.
    Fully,
    /// Run during a maintenance window: neither.
    Maintenance,
    /// Asked for soon after another check: neither.
    Extra,
}

impl Counts {
    pub(super) fn in_maintenance(maintenance: bool) -> Self {
        if maintenance {
            Self::Maintenance
        } else {
            Self::Fully
        }
    }
}

/// Inserts one result, unless its monitor is gone, and adds it to its hour's
/// rollup. Takes a shared lock on the monitor first, so a concurrent delete
/// either waits for this transaction or has already removed the monitor, and
/// the result is skipped instead of failing the whole batch.
///
/// A result that does not count [`Fully`](Counts::Fully) is flagged and counted only
/// in a column of its own in the rollup, so uptime and latency leave it out.
///
/// An agent runs a monitor once per schedule slot, so storage keeps at most
/// one of its results per slot of the monitor's current interval: one whose
/// slot already holds a result of the same agent (the same result sent
/// again, or another one no honest agent sends) is skipped, rollup
/// included, so a leaked agent token cannot pad the history. Node results
/// are always added.
///
/// The check reads before it inserts, so every transaction that writes an
/// agent's result takes [`lock_agent_results`] for its monitor first, and
/// such writes for one monitor, from any process, run one at a time.
pub(super) async fn append(conn: &mut Conn, result: &CheckResult, counts: Counts) -> Result<()> {
    let monitor = sql_id(result.monitor.get());
    let live = sqlx::query(SHARE_MONITOR)
        .bind(monitor)
        .fetch_optional(&mut *conn)
        .await?
        .is_some();
    if !live {
        return Ok(());
    }
    if result.location.is_agent() && slot_taken(conn, result).await? {
        return Ok(());
    }
    let started_at = ms(result.started_at);
    let elapsed = i64::try_from(result.elapsed.as_millis()).unwrap_or(i64::MAX);
    let (up, status, failure) = match &result.outcome {
        Outcome::Up { status } => (true, status.map(i64::from), None),
        Outcome::Down { failure } => (false, None, Some(Json(failure))),
    };
    let inserted = sqlx::query(
        "INSERT INTO check_results \
         (monitor_id, location_id, started_at, elapsed_ms, up, status_code, failure, \
         tls_days_remaining, maintenance, extra) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
         ON CONFLICT DO NOTHING",
    )
    .bind(monitor)
    .bind(sql_id(result.location.get()))
    .bind(started_at)
    .bind(elapsed)
    .bind(up)
    .bind(status)
    .bind(failure)
    .bind(result.tls_days_remaining.map(i64::from))
    .bind(counts == Counts::Maintenance)
    .bind(counts == Counts::Extra)
    .execute(&mut *conn)
    .await?;
    if inserted.rows_affected() == 0 {
        return Ok(());
    }
    if counts != Counts::Fully {
        sqlx::query(
            "INSERT INTO check_rollups \
             (monitor_id, hour_start, checks, up, latency_sum_ms, latency_max_ms, \
             maintenance_checks, extra_checks) VALUES ($1, $2, 0, 0, 0, NULL, $3, $4) \
             ON CONFLICT (monitor_id, hour_start) DO UPDATE SET \
             maintenance_checks = check_rollups.maintenance_checks + excluded.maintenance_checks, \
             extra_checks = check_rollups.extra_checks + excluded.extra_checks",
        )
        .bind(monitor)
        .bind(floor_to(started_at, HOUR_MS))
        .bind(i64::from(counts == Counts::Maintenance))
        .bind(i64::from(counts == Counts::Extra))
        .execute(conn)
        .await?;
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

/// Fixed first key of [`lock_agent_results`]' advisory locks.
const AGENT_RESULTS_LOCK_CLASS: i32 = 0x5546_0001;

/// Takes the lock that serializes writes of agent results, on Postgres,
/// for the monitor of each agent result in `results`, in key order. Call it
/// first in the transaction, before any other lock: see
/// `LOCK_AGENT_RESULTS`. A no-op on SQLite, whose write transactions run
/// one at a time.
pub(super) async fn lock_agent_results(conn: &mut Conn, results: &[CheckResult]) -> Result<()> {
    for key in agent_lock_keys(results) {
        sqlx::query(LOCK_AGENT_RESULTS)
            .bind(AGENT_RESULTS_LOCK_CLASS)
            .bind(key)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// The advisory lock keys for the monitors of the agent results in
/// `results`, sorted and without repeats, so every transaction takes them
/// in the same order. Ids past 2^31 share a key with a smaller one, which
/// only makes their writes wait for each other.
fn agent_lock_keys(results: &[CheckResult]) -> Vec<i32> {
    let mut keys: Vec<i32> = results
        .iter()
        .filter(|result| result.location.is_agent())
        .map(|result| (result.monitor.get() % (1 << 31)) as i32)
        .collect();
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// Whether the agent at `result.location` already has a result stored in
/// the monitor's schedule slot that `result` started in. The transaction
/// holds [`lock_agent_results`] for the monitor, so no other write fills
/// the slot meanwhile.
async fn slot_taken(conn: &mut Conn, result: &CheckResult) -> Result<bool> {
    let monitor = sql_id(result.monitor.get());
    let secs: Option<i64> = sqlx::query_scalar("SELECT interval_secs FROM monitors WHERE id = $1")
        .bind(monitor)
        .fetch_optional(&mut *conn)
        .await?;
    // An interval out of range cannot be stored; treat it as the shortest,
    // the narrowest slot, which never hides a result an agent would send.
    let interval = secs
        .and_then(|secs| u32::try_from(secs).ok())
        .and_then(|secs| Interval::from_secs(secs).ok())
        .unwrap_or(Interval::MIN);
    let start = slot_start(result.monitor, interval, result.started_at);
    let end = start.saturating_add(interval.duration());
    let taken = sqlx::query(
        "SELECT 1 FROM check_results WHERE monitor_id = $1 AND location_id = $2 \
         AND started_at >= $3 AND started_at < $4 LIMIT 1",
    )
    .bind(monitor)
    .bind(sql_id(result.location.get()))
    .bind(ms(start))
    .bind(ms(end))
    .fetch_optional(conn)
    .await?
    .is_some();
    Ok(taken)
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
    tls_days_remaining: Option<i64>,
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
            tls_days_remaining: self
                .tls_days_remaining
                .map(u32::try_from)
                .transpose()
                .map_err(|_| StorageError::bad_value("TLS days remaining"))?,
        })
    }
}

/// When the newest stored result for `monitor` started, from any location,
/// maintenance results included.
pub(super) async fn newest(pool: &Pool, monitor: MonitorId) -> Result<Option<Timestamp>> {
    let newest: Option<i64> =
        sqlx::query_scalar("SELECT MAX(started_at) FROM check_results WHERE monitor_id = $1")
            .bind(sql_id(monitor.get()))
            .fetch_one(pool)
            .await?;
    Ok(newest.map(time))
}

/// The columns of a [`ResultRow`], from `check_results r`.
macro_rules! result_columns {
    () => {
        "r.monitor_id, r.location_id, r.started_at, r.elapsed_ms, r.up, r.status_code, \
         r.failure, r.tls_days_remaining"
    };
}

pub(super) async fn list(
    conn: &mut Conn,
    monitor: MonitorId,
    range: TimeRange,
    page: Page,
) -> Result<Vec<CheckResult>> {
    let (limit, offset) = page.sql();
    let rows: Vec<ResultRow> = sqlx::query_as(concat!(
        "SELECT ",
        result_columns!(),
        " FROM check_results r \
         WHERE r.monitor_id = $1 AND r.started_at >= $2 AND r.started_at < $3 \
         ORDER BY r.started_at DESC, r.id DESC LIMIT $4 OFFSET $5"
    ))
    .bind(sql_id(monitor.get()))
    .bind(ms(range.from))
    .bind(ms(range.to))
    .bind(limit)
    .bind(offset)
    .fetch_all(conn)
    .await?;
    rows.into_iter().map(ResultRow::into_result).collect()
}

/// The failures among [`list`]'s results.
///
/// The index on `(monitor_id, started_at)` does not say which results are
/// failures, so going through the range reads each of its rows from the
/// table: for a monitor that never failed, a month's 130,000 at one check
/// every 20 s, scattered between other monitors' rows. A partial index on
/// failures would avoid that, but building it reads the whole table while
/// the upgrade waits, and there is no need: the rollups, written with every
/// result, already say which hours to look in.
pub(super) async fn failed(
    conn: &mut Conn,
    monitor: MonitorId,
    range: TimeRange,
    page: Page,
) -> Result<Vec<CheckResult>> {
    let (limit, offset) = page.sql();
    let (first_result, first_rollup): (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT (SELECT MIN(started_at) FROM check_results \
         WHERE monitor_id = $1 AND started_at >= $2), \
         (SELECT MIN(hour_start) FROM check_rollups WHERE monitor_id = $1)",
    )
    .bind(sql_id(monitor.get()))
    .bind(ms(range.from))
    .fetch_one(&mut *conn)
    .await?;
    let Some(first_result) = first_result else {
        return Ok(Vec::new());
    };
    // Rollups are normally kept longer than raw results. Set to be kept
    // shorter, they say nothing about the oldest results, and only reading
    // the range finds the failures there.
    let by_hour = first_rollup.is_some_and(|hour| hour <= first_result);
    let mut query = sqlx::query_as(if by_hour {
        FAILED_BY_HOUR
    } else {
        FAILED_BY_RANGE
    })
    .bind(sql_id(monitor.get()))
    .bind(ms(range.from))
    .bind(ms(range.to))
    .bind(limit)
    .bind(offset);
    if by_hour {
        query = query.bind(floor_to(ms(range.from), HOUR_MS));
    }
    let rows: Vec<ResultRow> = query.fetch_all(conn).await?;
    rows.into_iter().map(ResultRow::into_result).collect()
}

/// Reads the raw results of only the hours, from `$6` on, that a rollup says
/// had a failure, or a check that it counts apart and without its outcome.
///
/// Both databases find the hours newest first, look up each hour's results
/// in turn (see `for_each_hour`) and stop once the page is full, so a
/// monitor that fails all the time is as quick. Each hour's bounds are cut
/// to the range here, not in conditions of their own, of which SQLite might
/// pick the range's for the index and read all of it again for every hour.
const FAILED_BY_HOUR: &str = concat!(
    "SELECT ",
    result_columns!(),
    " FROM check_rollups h ",
    for_each_hour!(
        "r.monitor_id = $1 \
         AND r.started_at >= CASE WHEN h.hour_start < $2 THEN $2 ELSE h.hour_start END \
         AND r.started_at < CASE WHEN h.hour_start + 3600000 > $3 THEN $3 \
             ELSE h.hour_start + 3600000 END \
         AND r.up = FALSE"
    ),
    " h.monitor_id = $1 AND h.hour_start >= $6 AND h.hour_start < $3 \
     AND (h.up < h.checks OR h.maintenance_checks > 0 OR h.extra_checks > 0) \
     ORDER BY h.hour_start DESC, r.started_at DESC, r.id DESC LIMIT $4 OFFSET $5"
);

const FAILED_BY_RANGE: &str = concat!(
    "SELECT ",
    result_columns!(),
    " FROM check_results r \
     WHERE r.monitor_id = $1 AND r.started_at >= $2 AND r.started_at < $3 AND r.up = FALSE \
     ORDER BY r.started_at DESC, r.id DESC LIMIT $4 OFFSET $5"
);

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

/// Sums the check counts [`hours_and_edges`] produces.
macro_rules! counts {
    () => {
        "COALESCE(CAST(SUM(checks) AS BIGINT), 0) AS checks, \
         COALESCE(CAST(SUM(up_count) AS BIGINT), 0) AS up_count"
    };
}

/// Sums the latency columns [`hours_and_edges`] produces.
macro_rules! latency {
    () => {
        "COALESCE(CAST(SUM(latency_sum) AS BIGINT), 0) AS latency_sum, \
         MAX(latency_max) AS latency_max"
    };
}

/// The edge hours `$8` and `$9` whose in-range part starts before the
/// highest `prune_results` cutoff, so its raw rows may be gone. Those hours
/// are read from their rollup whole. The in-range part of an edge hour
/// starts at `$6` (the range start) for the first hour and at the hour start
/// otherwise, so it starts before the cutoff when both do. Before any prune,
/// `raw_retention` is empty and no hour falls back. Materialized, or SQLite
/// would read the monitor's rollups again for every raw row it checks.
macro_rules! pruned {
    () => {
        "WITH pruned AS MATERIALIZED (SELECT r.hour_start FROM check_rollups r \
         JOIN raw_retention m ON r.hour_start < m.pruned_before AND $6 < m.pruned_before \
         WHERE r.monitor_id = $1 AND r.hour_start IN ($8, $9)) "
    };
}

/// One row per rollup hour in `[$2, $3)` or in `pruned`, and one per raw
/// result in the partial hours `[$6, $2)` and `[$3, $7)` outside `pruned`,
/// each keyed by bucket `k = (start - $4) / $5`. A single statement, so both
/// sources come from the same snapshot. Needs [`pruned`] in front.
macro_rules! hours_and_edges {
    () => {
        "SELECT (hour_start - $4) / $5 AS k, checks, up AS up_count, \
         latency_sum_ms AS latency_sum, latency_max_ms AS latency_max \
         FROM check_rollups WHERE monitor_id = $1 \
         AND ((hour_start >= $2 AND hour_start < $3) \
         OR hour_start IN (SELECT hour_start FROM pruned)) \
         UNION ALL \
         SELECT (started_at - $4) / $5, 1, CASE WHEN up THEN 1 ELSE 0 END, \
         CASE WHEN up THEN elapsed_ms ELSE 0 END, CASE WHEN up THEN elapsed_ms END \
         FROM check_results WHERE monitor_id = $1 AND maintenance = FALSE AND extra = FALSE \
         AND ((started_at >= $6 AND started_at < $2) OR (started_at >= $3 AND started_at < $7)) \
         AND NOT EXISTS (SELECT 1 FROM pruned p \
         WHERE started_at >= p.hour_start AND started_at < p.hour_start + 3600000)"
    };
}

/// How rollups and raw rows split a range.
struct Plan {
    /// The whole hours rollups serve, `[first, last)`. With none, or without
    /// rollups, an empty span at the end, so raw rows cover the whole range.
    first: i64,
    last: i64,
    /// The partial hours at either end, which fall back to their rollup once
    /// their raw rows are pruned. `None` without rollups.
    edges: [Option<i64>; 2],
}

impl Plan {
    fn new(range: TimeRange, rollups: bool) -> Self {
        let (from, to) = (ms(range.from), ms(range.to));
        let (first, last) = (ceil_to(from, HOUR_MS), floor_to(to, HOUR_MS));
        if !rollups || from == to {
            return Self {
                first: to,
                last: to,
                edges: [None, None],
            };
        }
        if first < last {
            Self {
                first,
                last,
                edges: [
                    (from < first).then_some(floor_to(from, HOUR_MS)),
                    (to > last).then_some(last),
                ],
            }
        } else {
            // Within at most two hours, none of them whole.
            Self {
                first: to,
                last: to,
                edges: [
                    Some(floor_to(from, HOUR_MS)),
                    Some(floor_to(to - 1, HOUR_MS)),
                ],
            }
        }
    }
}

/// Whole hours from rollups, partial hours at the ends from raw rows. Sums
/// counts only, so no latency total can overflow.
pub(super) async fn uptime(
    conn: &mut Conn,
    monitor: MonitorId,
    range: TimeRange,
) -> Result<Uptime> {
    let plan = Plan::new(range, true);
    let row: TotalsRow = sqlx::query_as(concat!(
        pruned!(),
        "SELECT ",
        counts!(),
        ", CAST(0 AS BIGINT) AS latency_sum, CAST(NULL AS BIGINT) AS latency_max FROM (",
        hours_and_edges!(),
        ") AS t"
    ))
    .bind(sql_id(monitor.get()))
    .bind(plan.first)
    .bind(plan.last)
    .bind(0_i64)
    .bind(1_i64)
    .bind(ms(range.from))
    .bind(ms(range.to))
    .bind(plan.edges[0])
    .bind(plan.edges[1])
    .fetch_one(conn)
    .await?;
    Ok(row.totals().uptime())
}

/// Like [`uptime`], per bucket. Rollups serve whole hours only when the
/// width is a whole number of hours, so each hour falls in one bucket.
pub(super) async fn series(
    conn: &mut Conn,
    monitor: MonitorId,
    range: TimeRange,
    width: Duration,
) -> Result<Vec<Bucket>> {
    let width = bucket_width(range, width)?;
    if range.from == range.to {
        return Ok(Vec::new());
    }
    let origin = floor_to(ms(range.from), width);
    let plan = Plan::new(range, uses_rollups(width));
    let rows: Vec<TotalsRow> = sqlx::query_as(concat!(
        pruned!(),
        "SELECT k, ",
        counts!(),
        ", ",
        latency!(),
        " FROM (",
        hours_and_edges!(),
        ") AS t GROUP BY k ORDER BY k"
    ))
    .bind(sql_id(monitor.get()))
    .bind(plan.first)
    .bind(plan.last)
    .bind(origin)
    .bind(width)
    .bind(ms(range.from))
    .bind(ms(range.to))
    .bind(plan.edges[0])
    .bind(plan.edges[1])
    .fetch_all(conn)
    .await?;
    // An hour with only checks that count apart has a rollup row, but none.
    Ok(rows
        .iter()
        .filter(|row| row.checks > 0)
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
        "SELECT (hour_start - $2) / $4 AS k, \
         COALESCE(CAST(SUM(checks) AS BIGINT), 0) AS checks, \
         COALESCE(CAST(SUM(up) AS BIGINT), 0) AS up_count, \
         CAST(0 AS BIGINT) AS latency_sum, CAST(NULL AS BIGINT) AS latency_max",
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

/// Raises the raw retention mark to `before`, never lowering it, then
/// deletes raw results before it.
///
/// The mark commits first: from then on aggregates read those hours from
/// their rollups, whether or not their raw rows are gone yet. On SQLite the
/// rows go about an hour of results at a time, so a large backlog, such as
/// after retention is lowered, never holds its one write lock for long. Each
/// slice starts at the oldest row left, not where the last one ended, so a
/// gap, or a row from a wrong clock, costs one slice and not many empty ones.
pub(super) async fn prune_results(pool: &Pool, before: Timestamp) -> Result<u64> {
    let before = ms(before);
    sqlx::query(
        "INSERT INTO raw_retention (id, pruned_before) VALUES (1, $1) \
         ON CONFLICT (id) DO UPDATE SET pruned_before = CASE \
             WHEN excluded.pruned_before > raw_retention.pruned_before \
             THEN excluded.pruned_before ELSE raw_retention.pruned_before END",
    )
    .bind(before)
    .execute(pool)
    .await?;
    if !PRUNE_IN_SLICES {
        let done = sqlx::query(PRUNE_RESULTS).bind(before).execute(pool);
        return Ok(done.await?.rows_affected());
    }
    let mut deleted = 0;
    loop {
        // Each monitor's oldest comes from the start of its index range.
        let (oldest,): (Option<i64>,) = sqlx::query_as(
            "SELECT MIN(t.oldest) FROM (SELECT (SELECT MIN(r.started_at) FROM check_results r \
             WHERE r.monitor_id = m.id) AS oldest FROM monitors m) AS t",
        )
        .fetch_one(pool)
        .await?;
        let Some(oldest) = oldest.filter(|&oldest| oldest < before) else {
            return Ok(deleted);
        };
        let done = sqlx::query(PRUNE_RESULTS)
            .bind(oldest.saturating_add(HOUR_MS).min(before))
            .execute(pool)
            .await?;
        deleted += done.rows_affected();
    }
}

/// Deletes all of a monitor's results with `delete_some`
/// (`DELETE_SOME_RESULTS`), one short transaction after another.
pub(super) async fn delete_in_slices(
    pool: &Pool,
    delete_some: &'static str,
    monitor: i64,
) -> Result<()> {
    const SLICE: u32 = 2_000;
    loop {
        let done = sqlx::query(delete_some)
            .bind(monitor)
            .bind(i64::from(SLICE))
            .execute(pool)
            .await?;
        if done.rows_affected() < u64::from(SLICE) {
            return Ok(());
        }
    }
}

/// Deletes hourly rollups before `before`. On Postgres it skips rows another
/// transaction has locked (see `PRUNE_ROLLUPS`), which a later run deletes.
pub(super) async fn prune_rollups(pool: &Pool, before: Timestamp) -> Result<u64> {
    let done = sqlx::query(PRUNE_ROLLUPS)
        .bind(ms(before))
        .execute(pool)
        .await?;
    Ok(done.rows_affected())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use uptimefish_core::{
        AGENT_LOCATION_MIN, CheckResult, LocationId, MonitorId, Outcome, Timestamp,
    };

    use super::agent_lock_keys;

    fn result(monitor: u64, location: u64) -> CheckResult {
        CheckResult {
            monitor: MonitorId(monitor),
            location: LocationId(location),
            started_at: Timestamp::from_unix_millis(0),
            elapsed: Duration::ZERO,
            outcome: Outcome::Up { status: None },
            tls_days_remaining: None,
        }
    }

    #[test]
    fn lock_keys_are_sorted_after_mapping() {
        let agent = AGENT_LOCATION_MIN;
        // 2^31 + 1 maps to 1, so it comes before 2 whatever the id order.
        let keys = agent_lock_keys(&[
            result(2, agent),
            result((1 << 31) + 1, agent),
            result(2, agent),
            result(5, 1),
        ]);
        assert_eq!(keys, [1, 2], "node results take no lock; keys repeat once");
        assert_eq!(
            agent_lock_keys(&[result(1, agent), result((1 << 31) + 2, agent)]),
            [1, 2]
        );
    }
}
