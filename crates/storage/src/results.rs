//! Querying check results, and the aggregates charts and status pages use.
//!
//! # Raw rows and hourly rollups
//!
//! At one check a minute, a monitor makes about 130,000 results in 90 days,
//! so hundreds of monitors make tens of millions of rows. Charts over days
//! and status-page bars over 90 days must not scan them. So every appended
//! result also updates one row per monitor per UTC hour in a rollup table,
//! in the same transaction: check count, up count, and the latency sum and
//! maximum of up checks. That keeps rollups exact without a background job,
//! at the cost of one small upsert per result.
//!
//! Raw results are for recent detail and can be pruned after days or weeks
//! with [`prune_results`](crate::Storage::prune_results). Rollups are about
//! 1/60 the size and can be kept for months with
//! [`prune_rollups`](crate::Storage::prune_rollups).
//!
//! - [`uptime`](crate::Storage::uptime) reads rollups for the whole hours in
//!   the range and raw rows for the partial hours at either end, so it is
//!   exact while raw rows for the ends are kept. Storage records the highest
//!   cutoff [`prune_results`](crate::Storage::prune_results) has applied, and
//!   an end hour whose in-range part starts before it is read from its rollup
//!   whole instead, which may include checks just outside the range but
//!   never drops the hour. If that rollup was pruned too, the raw rows left
//!   are counted, and if it was then rebuilt by late results, only those
//!   late results are; keeping rollups at least as long as raw rows avoids both.
//! - [`series`](crate::Storage::series) does the same per bucket when the
//!   bucket width is a whole number of hours, and reads raw rows otherwise,
//!   so narrower buckets only cover times whose raw rows are kept.
//! - [`daily_uptime`](crate::Storage::daily_uptime) reads rollups only.
//! - [`failed_results`](crate::Storage::failed_results) returns raw rows, and
//!   reads rollups to skip the hours without a failure. Where raw rows go
//!   back further than the monitor's rollups it reads every raw row in the
//!   range instead, which is slower. A rollup that was pruned and rebuilt by
//!   late results is taken at its word here too.
//!
//! `uptime` and `series` are each one SQL statement, so rollups and raw rows
//! are read from the same snapshot.
//!
//! Latency figures cover up checks only, so a timeout does not show as a
//! latency spike.
//!
//! Checks run during a maintenance window (see [`crate::maintenance`]) are
//! stored flagged and counted in a separate rollup column, so none of the
//! figures above include them; [`crate::dashboard`] reports them apart.
//!
//! Uptime is the share of checks that were up, which is only fair while each
//! check stands for the same length of time. So a check run beyond the
//! schedule, because someone asked for one soon after another, is kept the
//! same way: flagged, counted in a column of its own, listed with the other
//! results and left out of the figures. See
//! [`append_extra_results`](crate::Storage::append_extra_results).

use std::time::Duration;

use serde::Serialize;
use uptimefish_core::Timestamp;

use crate::calendar::{DAY_MS, HOUR_MS};
use crate::error::StorageError;

/// Most buckets one [`series`](crate::Storage::series) call may return.
pub const MAX_BUCKETS: i64 = 10_000;
/// Most days one [`daily_uptime`](crate::Storage::daily_uptime) call may return.
pub const MAX_DAYS: u32 = 400;

/// A half-open time range, `from` inclusive and `to` exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeRange {
    pub from: Timestamp,
    pub to: Timestamp,
}

impl TimeRange {
    pub const fn new(from: Timestamp, to: Timestamp) -> Self {
        Self { from, to }
    }

    pub(crate) fn check(self) -> Result<Self, StorageError> {
        if self.from > self.to {
            return Err(StorageError::Invalid("the range ends before it starts"));
        }
        Ok(self)
    }
}

/// One page of a list, newest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Page {
    pub limit: u32,
    pub offset: u64,
}

impl Page {
    pub const fn new(limit: u32, offset: u64) -> Self {
        Self { limit, offset }
    }

    /// The first `limit` rows.
    pub const fn first(limit: u32) -> Self {
        Self { limit, offset: 0 }
    }

    pub(crate) fn sql(self) -> (i64, i64) {
        (
            i64::from(self.limit),
            i64::try_from(self.offset).unwrap_or(i64::MAX),
        )
    }
}

/// How many checks ran and how many were up.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Uptime {
    pub checks: u64,
    pub up: u64,
}

impl Uptime {
    /// Fraction of checks that were up, or `None` with no checks.
    pub fn ratio(self) -> Option<f64> {
        (self.checks > 0).then(|| self.up as f64 / self.checks as f64)
    }
}

/// One bucket of a chart series.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Bucket {
    /// Start of the bucket. Buckets are aligned to multiples of their width
    /// since the epoch.
    pub start: Timestamp,
    pub uptime: Uptime,
    /// Mean latency of up checks, rounded down to the millisecond.
    #[serde(with = "opt_millis")]
    pub latency_avg: Option<Duration>,
    /// Slowest up check.
    #[serde(with = "opt_millis")]
    pub latency_max: Option<Duration>,
}

/// Uptime for one UTC day, for status-page bars.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DayUptime {
    /// Midnight UTC at the start of the day.
    pub day: Timestamp,
    pub uptime: Uptime,
}

/// The aggregate columns every rollup and raw-row query returns:
/// checks, up, latency sum and latency max.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Totals {
    pub checks: i64,
    pub up: i64,
    pub latency_sum: i64,
    pub latency_max: Option<i64>,
}

impl Totals {
    pub(crate) fn uptime(self) -> Uptime {
        Uptime {
            checks: u64::try_from(self.checks).unwrap_or(0),
            up: u64::try_from(self.up).unwrap_or(0),
        }
    }

    pub(crate) fn bucket(self, start: i64) -> Bucket {
        let millis = |ms: i64| Duration::from_millis(u64::try_from(ms).unwrap_or(0));
        Bucket {
            start: Timestamp::from_unix_millis(start),
            uptime: self.uptime(),
            latency_avg: (self.up > 0).then(|| millis(self.latency_sum / self.up)),
            latency_max: self.latency_max.map(millis),
        }
    }
}

/// Checks a bucket width and returns it in milliseconds.
pub(crate) fn bucket_width(range: TimeRange, width: Duration) -> Result<i64, StorageError> {
    let width = i64::try_from(width.as_millis())
        .ok()
        .filter(|&w| w >= 1_000)
        .ok_or(StorageError::Invalid(
            "the bucket width must be at least one second",
        ))?;
    let span = range
        .to
        .as_unix_millis()
        .saturating_sub(range.from.as_unix_millis());
    if span / width >= MAX_BUCKETS {
        return Err(StorageError::Invalid("the range has too many buckets"));
    }
    Ok(width)
}

/// Whether a bucket width can be served from hourly rollups.
pub(crate) fn uses_rollups(width: i64) -> bool {
    width % HOUR_MS == 0
}

/// The first day of a `days`-day window ending with the day containing `now`.
pub(crate) fn daily_window(days: u32, now: Timestamp) -> Result<(i64, i64), StorageError> {
    if days == 0 || days > MAX_DAYS {
        return Err(StorageError::Invalid("days must be between 1 and 400"));
    }
    let today = crate::calendar::floor_to(now.as_unix_millis(), DAY_MS);
    let first = today.saturating_sub(i64::from(days - 1) * DAY_MS);
    Ok((first, today.saturating_add(DAY_MS)))
}

mod opt_millis {
    use std::time::Duration;

    use serde::Serializer;

    pub fn serialize<S: Serializer>(value: &Option<Duration>, s: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(d) => s.serialize_some(&u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            None => s.serialize_none(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(ms: i64) -> Timestamp {
        Timestamp::from_unix_millis(ms)
    }

    #[test]
    fn ratio() {
        assert_eq!(Uptime::default().ratio(), None);
        assert_eq!(Uptime { checks: 4, up: 3 }.ratio(), Some(0.75));
    }

    #[test]
    fn bucket_from_totals() {
        let totals = Totals {
            checks: 3,
            up: 2,
            latency_sum: 301,
            latency_max: Some(200),
        };
        let bucket = totals.bucket(60_000);
        assert_eq!(bucket.latency_avg, Some(Duration::from_millis(150)));
        assert_eq!(bucket.latency_max, Some(Duration::from_millis(200)));
        let none_up = Totals {
            checks: 1,
            ..Totals::default()
        }
        .bucket(0);
        assert_eq!(none_up.latency_avg, None);
        assert_eq!(
            serde_json::to_value(none_up).unwrap(),
            serde_json::json!({"start": 0, "uptime": {"checks": 1, "up": 0},
                "latency_avg": null, "latency_max": null})
        );
    }

    #[test]
    fn widths() {
        let day = TimeRange::new(ts(0), ts(DAY_MS));
        assert_eq!(bucket_width(day, Duration::from_secs(60)).unwrap(), 60_000);
        assert!(bucket_width(day, Duration::from_millis(999)).is_err());
        assert!(
            bucket_width(day, Duration::from_secs(1)).is_err(),
            "86,400 buckets"
        );
        assert!(uses_rollups(2 * HOUR_MS));
        assert!(!uses_rollups(90 * 60_000));
    }

    #[test]
    fn daily_windows() {
        let now = ts(10 * DAY_MS + 5);
        assert_eq!(daily_window(1, now).unwrap(), (10 * DAY_MS, 11 * DAY_MS));
        assert_eq!(daily_window(3, now).unwrap(), (8 * DAY_MS, 11 * DAY_MS));
        assert!(daily_window(0, now).is_err());
        assert!(daily_window(401, now).is_err());
        assert!(TimeRange::new(ts(2), ts(1)).check().is_err());
    }
}
