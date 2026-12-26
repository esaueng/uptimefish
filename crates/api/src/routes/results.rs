//! Check results: recent raw results, chart series and uptime.
//!
//! Times in queries are Unix milliseconds. Ranges are half-open, `from`
//! inclusive and `to` exclusive, and default to the last 24 hours.

use std::time::Duration;

use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use uptimefish_core::{MonitorId, Timestamp};
use uptimefish_storage::{Bucket, TimeRange, Uptime};

use super::{List, Paging};
use crate::auth::CurrentUser;
use crate::error::ApiError;
use crate::extract::{Path, Query};
use crate::state::ApiState;

const DAY: Duration = Duration::from_secs(86_400);
/// Narrowest chart bucket.
const MIN_WIDTH_SECS: u64 = 60;
/// Buckets a series aims for when the request does not set a width.
const TARGET_BUCKETS: u64 = 200;
/// Longest daily-uptime window, in days.
const MAX_DAYS: u32 = 400;

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ResultsQuery {
    from: Option<i64>,
    to: Option<i64>,
    outcome: Option<OutcomeFilter>,
    limit: Option<u32>,
    offset: Option<u64>,
}

/// Which results to list. There is no `up`: nearly every result is, so the
/// whole list serves as well.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum OutcomeFilter {
    Down,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SeriesQuery {
    from: Option<i64>,
    to: Option<i64>,
    /// Bucket width in seconds.
    width: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DailyQuery {
    days: Option<u32>,
}

/// `from`/`to`, defaulting to the 24 hours up to and including now.
fn range(state: &ApiState, from: Option<i64>, to: Option<i64>) -> Result<TimeRange, ApiError> {
    let to = to.map_or_else(
        || state.now().saturating_add(Duration::from_millis(1)),
        Timestamp::from_unix_millis,
    );
    let from = from.map_or_else(
        || Timestamp::from_unix_millis(to.as_unix_millis().saturating_sub(86_400_000)),
        Timestamp::from_unix_millis,
    );
    if from > to {
        return Err(ApiError::invalid("from must not be after to"));
    }
    Ok(TimeRange::new(from, to))
}

/// 404 unless the monitor is the caller's.
async fn monitor(state: &ApiState, current: &CurrentUser, id: u64) -> Result<MonitorId, ApiError> {
    let record = state
        .storage()
        .monitor(current.account(), MonitorId(id))
        .await?;
    Ok(record.monitor.id)
}

/// `GET /monitors/{id}/results`: raw results, or only the failed ones with
/// `outcome=down`, newest first.
pub(super) async fn list(
    State(state): State<ApiState>,
    current: CurrentUser,
    Path(id): Path<u64>,
    Query(query): Query<ResultsQuery>,
) -> Result<Response, ApiError> {
    let id = monitor(&state, &current, id).await?;
    let range = range(&state, query.from, query.to)?;
    let page = Paging {
        limit: query.limit,
        offset: query.offset,
    }
    .page()?;
    let (storage, account) = (state.storage(), current.account());
    let results = match query.outcome {
        None => storage.results(account, id, range, page).await?,
        Some(OutcomeFilter::Down) => storage.failed_results(account, id, range, page).await?,
    };
    Ok(List::paged(results, page).into_response())
}

#[derive(Debug, Serialize)]
struct Series {
    from: Timestamp,
    to: Timestamp,
    /// Bucket width in seconds.
    width: u64,
    buckets: Vec<Bucket>,
}

/// `GET /monitors/{id}/series`: uptime and latency per bucket, oldest first,
/// for charts. Empty buckets are left out.
pub(super) async fn series(
    State(state): State<ApiState>,
    current: CurrentUser,
    Path(id): Path<u64>,
    Query(query): Query<SeriesQuery>,
) -> Result<Response, ApiError> {
    let id = monitor(&state, &current, id).await?;
    let range = range(&state, query.from, query.to)?;
    let span_secs = range
        .to
        .duration_since(range.from)
        .unwrap_or_default()
        .as_secs();
    let width = match query.width {
        Some(width) if width < MIN_WIDTH_SECS => {
            return Err(ApiError::invalid("width must be at least 60 seconds"));
        }
        Some(width) => width,
        // Whole minutes, about TARGET_BUCKETS of them.
        None => (span_secs.div_ceil(TARGET_BUCKETS).div_ceil(60) * 60).max(MIN_WIDTH_SECS),
    };
    let buckets = state
        .storage()
        .series(current.account(), id, range, Duration::from_secs(width))
        .await?;
    Ok(axum::Json(Series {
        from: range.from,
        to: range.to,
        width,
        buckets,
    })
    .into_response())
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct UptimeView {
    pub checks: u64,
    pub up: u64,
    /// Up checks over all checks, or `null` with no checks.
    pub ratio: Option<f64>,
}

impl From<Uptime> for UptimeView {
    fn from(uptime: Uptime) -> Self {
        Self {
            checks: uptime.checks,
            up: uptime.up,
            ratio: uptime.ratio(),
        }
    }
}

/// `GET /monitors/{id}/uptime`: uptime over the last 24 hours and 7, 30 and
/// 90 days.
pub(super) async fn uptime(
    State(state): State<ApiState>,
    current: CurrentUser,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    let id = monitor(&state, &current, id).await?;
    let to = state.now().saturating_add(Duration::from_millis(1));
    let mut out = serde_json::Map::new();
    for (label, days) in [("24h", 1u32), ("7d", 7), ("30d", 30), ("90d", 90)] {
        let span = i64::try_from((DAY * days).as_millis()).unwrap_or(i64::MAX);
        let from = Timestamp::from_unix_millis(to.as_unix_millis().saturating_sub(span));
        let uptime = state
            .storage()
            .uptime(current.account(), id, TimeRange::new(from, to))
            .await?;
        let value = serde_json::to_value(UptimeView::from(uptime))
            .map_err(|error| ApiError::log("uptime serialisation failed", error))?;
        out.insert(label.to_owned(), value);
    }
    Ok(axum::Json(out).into_response())
}

/// `GET /monitors/{id}/daily?days=90`: uptime per UTC day, oldest first,
/// for status-page bars.
pub(super) async fn daily(
    State(state): State<ApiState>,
    current: CurrentUser,
    Path(id): Path<u64>,
    Query(query): Query<DailyQuery>,
) -> Result<Response, ApiError> {
    let id = monitor(&state, &current, id).await?;
    let days = query.days.unwrap_or(90);
    if days == 0 || days > MAX_DAYS {
        return Err(ApiError::invalid("days must be between 1 and 400"));
    }
    let daily = state
        .storage()
        .daily_uptime(current.account(), id, days, state.now())
        .await?;
    Ok(List::all(daily).into_response())
}
