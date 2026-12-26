//! The monitor list's filters and sorting, the batched dashboard view, bulk
//! changes and search.
//!
//! `GET /dashboard` answers the whole monitor list in one request, with a
//! fixed number of storage queries however many monitors the account has:
//! monitors, states, groups, tags, tag links, current maintenance and the
//! batched [`monitor_summaries`](uptimefish_storage::Storage::monitor_summaries).
//! Filtering and sorting happen here, in memory, since an account's
//! monitors are bounded by its limits.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use uptimefish_core::{Check, MonitorId, MonitorState, Status, Timestamp};
use uptimefish_storage::{
    MaintenanceFilter, MonitorGroupId, MonitorRecord, MonitorSummary, Page, RecentCheck, Role,
    SearchHit, TagId,
};

use super::groups::{GroupView, TagView};
use super::monitors::delete_to_the_end;
use super::results::UptimeView;
use crate::auth::{Admin, CurrentUser, RequireRole};
use crate::error::ApiError;
use crate::extract::{Json, Query};
use crate::state::ApiState;

/// Checks in the dashboard's recent strip unless the request says.
pub const DEFAULT_RECENT: u32 = 70;
/// Most results per kind a search returns unless the request says.
const DEFAULT_SEARCH_LIMIT: u32 = 10;

/// A monitor's status for filtering and display. Maintenance is reported
/// separately, as `in_maintenance`, since a monitor keeps its status during
/// a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorStatus {
    Up,
    Down,
    Pending,
    Paused,
}

impl MonitorStatus {
    /// From the stored settings and state. A monitor the engine has not
    /// reported on yet is pending.
    pub fn of(record: &MonitorRecord, state: Option<&MonitorState>) -> Self {
        if record.monitor.paused {
            return Self::Paused;
        }
        match state.map(|s| s.status) {
            Some(Status::Up) => Self::Up,
            Some(Status::Down) => Self::Down,
            Some(Status::Pending | Status::Paused) | None => Self::Pending,
        }
    }

    /// Down first, then pending, up and paused.
    fn rank(self) -> u8 {
        match self {
            Self::Down => 0,
            Self::Pending => 1,
            Self::Up => 2,
            Self::Paused => 3,
        }
    }
}

/// `?status=`: a status, or `maintenance` for monitors in a window now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusFilter {
    Up,
    Down,
    Pending,
    Paused,
    Maintenance,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortKey {
    /// Down, pending, up, paused; then by name.
    #[default]
    Status,
    Name,
    /// 24-hour uptime, lowest first; monitors without checks last.
    Uptime,
    /// Last status change, most recent first; never changed last.
    LastChange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortOrder {
    Asc,
    Desc,
}

/// Filters and sorting for `GET /monitors` and `GET /dashboard`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorQuery {
    pub status: Option<StatusFilter>,
    /// A group id, or `none` for ungrouped monitors.
    pub group: Option<String>,
    pub tag: Option<TagId>,
    /// Text the name contains, ignoring case.
    pub q: Option<String>,
    pub sort: Option<SortKey>,
    /// Reverses the key's natural order with `desc`.
    pub order: Option<SortOrder>,
    /// Dashboard only: checks in each recent strip, 0-200. Defaults to 70.
    pub recent: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupFilter {
    None,
    Id(MonitorGroupId),
}

impl MonitorQuery {
    fn group(&self) -> Result<Option<GroupFilter>, ApiError> {
        match self.group.as_deref() {
            None => Ok(None),
            Some("none") => Ok(Some(GroupFilter::None)),
            Some(id) => id
                .parse()
                .map(|id| Some(GroupFilter::Id(MonitorGroupId(id))))
                .map_err(|_| ApiError::bad_request("group must be an id or none")),
        }
    }
}

/// What filtering and sorting look at for one monitor.
pub(crate) struct Row<'a> {
    pub record: &'a MonitorRecord,
    pub status: MonitorStatus,
    pub in_maintenance: bool,
    pub tags: &'a [TagId],
    pub last_change_at: Option<Timestamp>,
    pub uptime_24h: Option<f64>,
}

/// Keeps the rows `query` selects, sorted as it asks.
pub(crate) fn filter_and_sort(
    rows: &mut Vec<Row<'_>>,
    query: &MonitorQuery,
) -> Result<(), ApiError> {
    let group = query.group()?;
    let text = query
        .q
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase);
    rows.retain(|row| {
        let status = match query.status {
            None => true,
            Some(StatusFilter::Maintenance) => row.in_maintenance,
            Some(StatusFilter::Up) => row.status == MonitorStatus::Up,
            Some(StatusFilter::Down) => row.status == MonitorStatus::Down,
            Some(StatusFilter::Pending) => row.status == MonitorStatus::Pending,
            Some(StatusFilter::Paused) => row.status == MonitorStatus::Paused,
        };
        let in_group = match group {
            None => true,
            Some(GroupFilter::None) => row.record.group.is_none(),
            Some(GroupFilter::Id(id)) => row.record.group == Some(id),
        };
        let tagged = query.tag.is_none_or(|tag| row.tags.contains(&tag));
        let named = text
            .as_deref()
            .is_none_or(|t| row.record.monitor.name.to_lowercase().contains(t));
        status && in_group && tagged && named
    });
    let by_name = |a: &Row<'_>, b: &Row<'_>| {
        a.record
            .monitor
            .name
            .to_lowercase()
            .cmp(&b.record.monitor.name.to_lowercase())
            .then(a.record.monitor.id.cmp(&b.record.monitor.id))
    };
    let key = query.sort.unwrap_or_default();
    let reverse = query.order == Some(SortOrder::Desc);
    rows.sort_by(|a, b| {
        let primary = match key {
            SortKey::Status => a.status.rank().cmp(&b.status.rank()),
            SortKey::Name => Ordering::Equal,
            // Missing values sort last either way.
            SortKey::Uptime => match (a.uptime_24h, b.uptime_24h) {
                (Some(x), Some(y)) => flip(x.total_cmp(&y), reverse),
                (Some(_), None) => return Ordering::Less,
                (None, Some(_)) => return Ordering::Greater,
                (None, None) => Ordering::Equal,
            },
            SortKey::LastChange => match (a.last_change_at, b.last_change_at) {
                (Some(x), Some(y)) => flip(y.cmp(&x), reverse),
                (Some(_), None) => return Ordering::Less,
                (None, Some(_)) => return Ordering::Greater,
                (None, None) => Ordering::Equal,
            },
        };
        let primary = match key {
            SortKey::Status | SortKey::Name => flip(primary, reverse),
            _ => primary,
        };
        primary.then_with(|| flip(by_name(a, b), reverse && key == SortKey::Name))
    });
    Ok(())
}

fn flip(ordering: Ordering, reverse: bool) -> Ordering {
    if reverse {
        ordering.reverse()
    } else {
        ordering
    }
}

/// The monitors in a maintenance window at `now`.
pub(crate) async fn in_maintenance(
    state: &ApiState,
    current: &CurrentUser,
    now: Timestamp,
) -> Result<HashSet<MonitorId>, ApiError> {
    let windows = state
        .storage()
        .maintenance_windows(
            current.account(),
            MaintenanceFilter::Current(now),
            Page::first(1000),
        )
        .await?;
    Ok(windows
        .iter()
        .filter(|w| w.is_active(now))
        .flat_map(|w| w.monitors.iter().copied())
        .collect())
}

/// Each monitor's tags, sorted.
pub(crate) async fn tags_by_monitor(
    state: &ApiState,
    current: &CurrentUser,
) -> Result<HashMap<MonitorId, Vec<TagId>>, ApiError> {
    let mut tags: HashMap<MonitorId, Vec<TagId>> = HashMap::new();
    for (monitor, tag) in state.storage().monitor_tags(current.account()).await? {
        tags.entry(monitor).or_default().push(tag);
    }
    Ok(tags)
}

/// The check type's name, as in the monitor's `check.type`.
pub fn check_kind(check: &Check) -> &'static str {
    match check {
        Check::Http(_) => "http",
        Check::Keyword { .. } => "keyword",
        Check::Json { .. } => "json",
        Check::Tcp(_) => "tcp",
        Check::Dns(_) => "dns",
        Check::Tls(_) => "tls",
        Check::Heartbeat(_) => "heartbeat",
    }
}

/// One monitor on the dashboard.
#[derive(Debug, Serialize)]
pub struct DashboardMonitor {
    pub id: MonitorId,
    pub name: String,
    /// The check type, such as `http` or `heartbeat`.
    pub kind: &'static str,
    pub group: Option<MonitorGroupId>,
    pub tags: Vec<TagId>,
    pub status: MonitorStatus,
    /// In a maintenance window now: its checks do not count or alert.
    pub in_maintenance: bool,
    /// At least one enabled channel alerts for it (the bell).
    pub alerts_enabled: bool,
    pub uptime_24h: UptimeView,
    pub uptime_30d: UptimeView,
    /// Mean latency of up checks in the last 24 hours.
    pub latency_avg_24h_ms: Option<u64>,
    /// When the status last changed.
    pub last_change_at: Option<Timestamp>,
    /// Recent checks, oldest first.
    pub recent: Vec<RecentCheck>,
}

/// Monitors by status, over the whole account.
#[derive(Debug, Default, Serialize)]
pub struct StatusCounts {
    pub all: usize,
    pub up: usize,
    pub down: usize,
    pub pending: usize,
    pub paused: usize,
    pub maintenance: usize,
}

/// `GET /dashboard`.
#[derive(Debug, Serialize)]
pub struct DashboardView {
    pub generated_at: Timestamp,
    /// Counts before filtering, for the status tabs.
    pub counts: StatusCounts,
    /// Every group, in display order, so empty ones can be shown too.
    pub groups: Vec<GroupView>,
    pub tags: Vec<TagView>,
    /// The monitors the query selects, in its order.
    pub monitors: Vec<DashboardMonitor>,
}

/// Builds the dashboard for the signed-in user's account.
pub async fn dashboard_view(
    state: &ApiState,
    current: &CurrentUser,
    query: &MonitorQuery,
) -> Result<DashboardView, ApiError> {
    let recent = query.recent.unwrap_or(DEFAULT_RECENT);
    if recent > 200 {
        return Err(ApiError::invalid("recent must be at most 200"));
    }
    let storage = state.storage();
    let account = current.account();
    let now = state.now();
    let records = storage.monitors(account).await?;
    let states: HashMap<MonitorId, MonitorState> =
        storage.account_states(account).await?.into_iter().collect();
    let summaries: HashMap<MonitorId, MonitorSummary> = storage
        .monitor_summaries(account, recent, now)
        .await?
        .into_iter()
        .map(|s| (s.monitor, s))
        .collect();
    let tags = tags_by_monitor(state, current).await?;
    let maintenance = in_maintenance(state, current, now).await?;
    let groups = storage.groups(account).await?;
    let all_tags = storage.tags(account).await?;

    let mut counts = StatusCounts::default();
    let mut rows: Vec<Row<'_>> = records
        .iter()
        .map(|record| {
            let id = record.monitor.id;
            let monitor_state = states.get(&id);
            let status = MonitorStatus::of(record, monitor_state);
            let row = Row {
                record,
                status,
                in_maintenance: maintenance.contains(&id),
                tags: tags.get(&id).map_or(&[], Vec::as_slice),
                last_change_at: monitor_state.and_then(|s| s.since),
                uptime_24h: summaries.get(&id).and_then(|s| s.uptime_24h.ratio()),
            };
            counts.all += 1;
            match status {
                MonitorStatus::Up => counts.up += 1,
                MonitorStatus::Down => counts.down += 1,
                MonitorStatus::Pending => counts.pending += 1,
                MonitorStatus::Paused => counts.paused += 1,
            }
            counts.maintenance += usize::from(row.in_maintenance);
            row
        })
        .collect();
    filter_and_sort(&mut rows, query)?;

    let mut summaries = summaries;
    let monitors = rows
        .into_iter()
        .map(|row| {
            let id = row.record.monitor.id;
            let summary = summaries.remove(&id);
            let (u24, u30, latency, recent, alerts) = match summary {
                Some(s) => (
                    s.uptime_24h,
                    s.uptime_30d,
                    s.latency_avg_24h,
                    s.recent,
                    s.alerts_enabled,
                ),
                None => Default::default(),
            };
            DashboardMonitor {
                id,
                name: row.record.monitor.name.clone(),
                kind: check_kind(&row.record.monitor.check),
                group: row.record.group,
                tags: row.tags.to_vec(),
                status: row.status,
                in_maintenance: row.in_maintenance,
                alerts_enabled: alerts,
                uptime_24h: u24.into(),
                uptime_30d: u30.into(),
                latency_avg_24h_ms: latency
                    .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
                last_change_at: row.last_change_at,
                recent,
            }
        })
        .collect();
    Ok(DashboardView {
        generated_at: now,
        counts,
        groups: groups.into_iter().map(GroupView::from).collect(),
        tags: all_tags.into_iter().map(TagView::from).collect(),
        monitors,
    })
}

/// `GET /dashboard`.
pub(super) async fn dashboard(
    State(state): State<ApiState>,
    current: CurrentUser,
    Query(query): Query<MonitorQuery>,
) -> Result<Response, ApiError> {
    Ok(axum::Json(dashboard_view(&state, &current, &query).await?).into_response())
}

/// Most monitors one bulk action names.
pub(super) const MAX_BULK: usize = 1000;

/// What `POST /monitors/bulk` does to the selected monitors.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum BulkAction {
    Pause,
    Resume,
    Delete,
    /// `group: null` ungroups them.
    MoveToGroup {
        group: Option<MonitorGroupId>,
    },
    AddTag {
        tag: TagId,
    },
    RemoveTag {
        tag: TagId,
    },
}

/// `{"monitors": [ids], "action": "...", ...}`.
#[derive(Debug, Clone, Deserialize)]
pub struct BulkInput {
    pub monitors: Vec<MonitorId>,
    #[serde(flatten)]
    pub action: BulkAction,
}

#[derive(Debug, Serialize)]
pub struct BulkResult {
    /// The monitors the request named, deduplicated.
    pub monitors: usize,
    /// How many changed. Pausing a paused monitor changes nothing.
    pub changed: usize,
}

/// Applies a bulk action for an owner or admin. Every monitor must be in the
/// caller's account, or nothing changes (404).
pub async fn bulk_change(
    state: &ApiState,
    current: &CurrentUser,
    input: &BulkInput,
) -> Result<BulkResult, ApiError> {
    current.require(Role::Admin)?;
    let account = current.account();
    let mut ids = input.monitors.clone();
    ids.sort();
    ids.dedup();
    if ids.len() > MAX_BULK {
        return Err(ApiError::invalid(format!(
            "at most {MAX_BULK} monitors at once"
        )));
    }
    let storage = state.storage();
    let now = state.now();
    let changed = match &input.action {
        BulkAction::Pause | BulkAction::Resume => {
            let paused = matches!(input.action, BulkAction::Pause);
            let changed = storage
                .set_monitors_paused(account, &ids, paused, now)
                .await?;
            for id in &changed {
                state.events().monitor_changed(*id);
            }
            changed.len()
        }
        BulkAction::Delete => {
            delete_to_the_end(state, account, ids.clone()).await?;
            ids.len()
        }
        BulkAction::MoveToGroup { group } => {
            storage
                .set_monitors_group(account, &ids, *group, now)
                .await?;
            ids.len()
        }
        BulkAction::AddTag { tag } => {
            storage.tag_monitors(account, &ids, *tag).await?;
            ids.len()
        }
        BulkAction::RemoveTag { tag } => {
            storage.untag_monitors(account, &ids, *tag).await?;
            ids.len()
        }
    };
    Ok(BulkResult {
        monitors: ids.len(),
        changed,
    })
}

/// `POST /monitors/bulk`.
pub(super) async fn bulk(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Json(input): Json<BulkInput>,
) -> Result<Response, ApiError> {
    Ok(axum::Json(bulk_change(&state, &current, &input).await?).into_response())
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SearchQuery {
    q: Option<String>,
    /// Most results of each kind, 1-100. Defaults to 10.
    limit: Option<u32>,
}

/// `GET /search?q=`: monitors, groups, status pages, maintenance windows
/// and incidents of the caller's account.
pub(super) async fn search(
    State(state): State<ApiState>,
    current: CurrentUser,
    Query(query): Query<SearchQuery>,
) -> Result<Response, ApiError> {
    let limit = query.limit.unwrap_or(DEFAULT_SEARCH_LIMIT);
    if limit == 0 || limit > 100 {
        return Err(ApiError::invalid("limit must be between 1 and 100"));
    }
    let text = query.q.unwrap_or_default();
    let hits: Vec<SearchHit> = state
        .storage()
        .search(current.account(), &text, limit)
        .await?;
    Ok(super::List::all(hits).into_response())
}
