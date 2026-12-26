//! Batched reads for the dashboard, status pages and search.
//!
//! Each call answers for many monitors in a fixed number of statements, so
//! the monitor list costs the same few queries for 5 monitors or 500:
//!
//! - [`monitor_summaries`](crate::Storage::monitor_summaries): per monitor,
//!   24-hour and 30-day uptime, 24-hour mean latency, the recent-checks
//!   strip and whether any enabled channel alerts for it. Four statements.
//! - [`hourly_buckets`](crate::Storage::hourly_buckets) and
//!   [`daily_buckets`](crate::Storage::daily_buckets): rollup buckets for a
//!   status page's monitors. One statement each.
//! - [`search`](crate::Storage::search): monitor, group, status page,
//!   maintenance and incident matches.
//!
//! Uptime here uses whole-hour rollups only: the 24-hour figure covers the
//! current hour so far and the 23 before it, and the 30-day one the current
//! hour and the 719 before it. That keeps the batch to index range scans
//! on the rollup table, at the cost of a window up to an hour shorter than
//! its name. Checks during maintenance count in neither.

use std::time::Duration;

use serde::Serialize;
use uptimefish_core::{MonitorId, Timestamp};

use crate::id::{IncidentId, MaintenanceId, MonitorGroupId, StatusPageId};
use crate::results::Uptime;

/// Most entries in a recent-checks strip.
pub const MAX_RECENT_CHECKS: u32 = 200;
/// Most hourly or daily buckets one call returns per monitor.
pub const MAX_BUCKETS_PER_MONITOR: u32 = 400;
/// Most results one search returns.
pub const MAX_SEARCH_RESULTS: u32 = 100;

/// One check in a recent-checks strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RecentCheck {
    pub at: Timestamp,
    pub status: CheckStatus,
    /// How long the check took, up or down.
    #[serde(rename = "latency_ms", serialize_with = "millis")]
    pub latency: Duration,
}

/// How a check went, for colouring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Up,
    Down,
    /// Run during a maintenance window, so it does not count, whatever its
    /// outcome.
    Maintenance,
}

/// Dashboard figures for one monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorSummary {
    pub monitor: MonitorId,
    /// Checks in the last 24 hours, outside maintenance.
    pub uptime_24h: Uptime,
    /// Checks in the last 30 days, outside maintenance.
    pub uptime_30d: Uptime,
    /// Mean latency of up checks in the last 24 hours.
    pub latency_avg_24h: Option<Duration>,
    /// The most recent checks, oldest first. Only checks from the last
    /// `recent` intervals (see the method) are considered, so a monitor
    /// paused long ago has an empty strip.
    pub recent: Vec<RecentCheck>,
    /// Whether at least one enabled channel alerts for the monitor.
    pub alerts_enabled: bool,
}

/// One hour or day of a monitor's checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RollupBucket {
    /// Start of the hour or UTC day.
    pub start: Timestamp,
    /// Checks outside maintenance.
    pub uptime: Uptime,
    /// Checks during maintenance.
    pub maintenance: u64,
}

impl RollupBucket {
    /// A status-page bar's colour for this bucket.
    pub fn status(&self) -> BarStatus {
        if self.uptime.checks == 0 {
            if self.maintenance > 0 {
                BarStatus::Maintenance
            } else {
                BarStatus::NoData
            }
        } else if self.uptime.up == self.uptime.checks {
            BarStatus::Up
        } else if self.uptime.up == 0 {
            BarStatus::Down
        } else {
            BarStatus::Partial
        }
    }
}

/// How a status-page bar is coloured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BarStatus {
    /// Every check was up: green.
    Up,
    /// Some checks failed: amber.
    Partial,
    /// Every check failed: red.
    Down,
    /// Only maintenance checks.
    Maintenance,
    /// No checks.
    NoData,
}

/// What a search result is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchKind {
    Monitor,
    Group,
    StatusPage,
    Maintenance,
    Incident,
}

/// One search result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchHit {
    pub kind: SearchKind,
    /// The id of the monitor, group, page, window or incident.
    pub id: u64,
    /// What to show: the name or title. An incident shows its monitor's name.
    pub title: String,
    /// Extra context: a page's slug, or an incident's start time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl SearchHit {
    pub(crate) fn monitor(id: MonitorId, title: String) -> Self {
        Self::new(SearchKind::Monitor, id.get(), title, None)
    }

    pub(crate) fn group(id: MonitorGroupId, title: String) -> Self {
        Self::new(SearchKind::Group, id.get(), title, None)
    }

    pub(crate) fn page(id: StatusPageId, title: String, slug: String) -> Self {
        Self::new(SearchKind::StatusPage, id.get(), title, Some(slug))
    }

    pub(crate) fn maintenance(id: MaintenanceId, title: String) -> Self {
        Self::new(SearchKind::Maintenance, id.get(), title, None)
    }

    pub(crate) fn incident(id: IncidentId, monitor: String, started_at: Timestamp) -> Self {
        Self::new(
            SearchKind::Incident,
            id.get(),
            monitor,
            Some(started_at.as_unix_millis().to_string()),
        )
    }

    fn new(kind: SearchKind, id: u64, title: String, detail: Option<String>) -> Self {
        Self {
            kind,
            id,
            title,
            detail,
        }
    }
}

/// Like [`contains_pattern`], lowercased to match `LOWER(column)`.
pub(crate) fn like_pattern(text: &str) -> String {
    contains_pattern(&text.to_lowercase())
}

/// Escapes `%`, `_` and `\` for a `LIKE ... ESCAPE '\'` pattern and wraps the
/// text in `%`.
pub(crate) fn contains_pattern(text: &str) -> String {
    let mut pattern = String::with_capacity(text.len() + 2);
    pattern.push('%');
    for c in text.chars() {
        if matches!(c, '%' | '_' | '\\') {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern.push('%');
    pattern
}

fn millis<S: serde::Serializer>(value: &Duration, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_u64(u64::try_from(value.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_escape_wildcards() {
        assert_eq!(like_pattern("Api"), "%api%");
        assert_eq!(like_pattern("100%_a\\b"), "%100\\%\\_a\\\\b%");
        assert_eq!(contains_pattern("A_b"), "%A\\_b%");
    }

    #[test]
    fn bar_colours() {
        let bucket = |checks, up, maintenance| RollupBucket {
            start: Timestamp::EPOCH,
            uptime: Uptime { checks, up },
            maintenance,
        };
        assert_eq!(bucket(0, 0, 0).status(), BarStatus::NoData);
        assert_eq!(bucket(0, 0, 3).status(), BarStatus::Maintenance);
        assert_eq!(bucket(60, 60, 0).status(), BarStatus::Up);
        assert_eq!(bucket(60, 59, 1).status(), BarStatus::Partial);
        assert_eq!(bucket(60, 0, 0).status(), BarStatus::Down);
    }
}
