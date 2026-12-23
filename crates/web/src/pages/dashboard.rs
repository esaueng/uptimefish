//! The Monitors page: every monitor under its group, with a strip of its
//! recent checks, 24-hour and 30-day uptime, average response time and
//! when its status last changed. Filters, search and sorting are query
//! parameters, so every view has a URL; the table refreshes itself by
//! polling a fragment with the same parameters.

use std::collections::{HashMap, HashSet};

use askama::Template;
use axum::extract::{Path, RawQuery, State};
use axum::http::HeaderMap;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Redirect, Response};
use uptimefish_api::actions;
use uptimefish_core::{MonitorId, MonitorState, Timestamp};
use uptimefish_storage::{
    AccountId, ChannelId, CheckStatus, MonitorGroupId, MonitorRecord, MonitorSummary, TagId, Uptime,
};

use super::monitors::path_id;
use super::{StatusView, html, public, states, status_of};
use crate::auth::{SignedIn, safe_next, see_other};
use crate::done::said_of;
use crate::error::WebError;
use crate::format;
use crate::forms::monitor::target;
use crate::layout::Layout;
use crate::state::WebState;
use crate::strip::{self, CheckKind, Strip, StripCheck};
use crate::theme;

/// Most monitors one bulk action changes.
const MAX_BULK: usize = 500;

/// A percentage cell: the text and a class that flags low values.
pub(crate) struct Pct {
    pub text: String,
    /// `""`, `low` (under 99.5%) or `bad` (under 95%).
    pub class: &'static str,
}

impl Pct {
    fn of(uptime: Uptime) -> Self {
        match uptime.ratio() {
            None => Self {
                text: "–".to_owned(),
                class: "",
            },
            Some(ratio) => Self {
                text: format::short_percent(ratio, 2),
                class: if ratio < 0.95 {
                    "bad"
                } else if ratio < 0.995 {
                    "low"
                } else {
                    ""
                },
            },
        }
    }
}

/// A past moment, shown as "3 hours ago" and kept current by `time.js`.
pub(crate) struct When {
    pub iso: String,
    pub words: String,
    pub exact: String,
    /// How long since, briefly: `7m`, `5h 20m`.
    pub span: String,
}

impl When {
    pub(crate) fn of(now: Timestamp, at: Timestamp) -> Self {
        Self {
            iso: format::iso(at),
            words: format::ago_words(now, at),
            exact: format::time(at),
            span: format::duration(now.duration_since(at).unwrap_or_default()),
        }
    }
}

/// One monitor's row.
pub(crate) struct Row {
    pub id: u64,
    pub name: String,
    pub status: StatusView,
    /// Whether an enabled channel alerts for it.
    pub alerts: bool,
    pub tags: Vec<String>,
    pub strip: Strip,
    pub day: Pct,
    pub month: Pct,
    pub avg: Option<String>,
    pub changed: Option<When>,
    /// Whether its details show.
    pub open: bool,
    /// For sorting.
    day_ratio: Option<f64>,
    changed_at: Option<Timestamp>,
    day_uptime: Uptime,
    group: Option<u64>,
    search: String,
}

impl Row {
    /// Since when it has the status shown. Unknown during maintenance:
    /// `changed` is when the monitor last went up or down.
    fn since(&self) -> Option<&When> {
        self.changed
            .as_ref()
            .filter(|_| self.status != StatusView::MAINTENANCE)
    }
}

/// A group of rows under a collapsible header.
pub(crate) struct Group {
    /// The cookie key that remembers it collapsed: `g{id}`, or `none` for
    /// ungrouped monitors.
    pub key: String,
    pub name: String,
    /// False when grouping is off or nothing is grouped: no header row.
    pub header: bool,
    pub rows: Vec<Row>,
    pub dot: &'static str,
    /// "all up", "2 down" and so on.
    pub state: String,
    pub state_class: &'static str,
    pub uptime: Pct,
    pub collapsed: bool,
}

/// How many monitors have each status, before filtering.
#[derive(Debug, Default)]
pub(crate) struct Counts {
    pub all: usize,
    pub up: usize,
    pub down: usize,
    pub paused: usize,
    pub pending: usize,
    /// In a maintenance window now.
    pub maintenance: usize,
}

impl Counts {
    /// Dashboard shortcuts and their poll targets share the same keys.
    fn chips(&self) -> [(Option<&'static str>, &'static str, usize); 6] {
        [
            (None, "All", self.all),
            (Some("up"), "Up", self.up),
            (Some("down"), "Down", self.down),
            (Some("pending"), "Pending", self.pending),
            (Some("paused"), "Paused", self.paused),
            (Some("maint"), "Maintenance", self.maintenance),
        ]
    }
}

/// How the list is sorted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Sort {
    /// Down first, then pending, up and paused; by name within each.
    #[default]
    Status,
    Name,
    /// Lowest 24-hour uptime first.
    Uptime,
    /// Most recent status change first.
    Changed,
}

impl Sort {
    const ALL: [(Sort, &'static str, &'static str); 4] = [
        (Sort::Status, "status", "Status"),
        (Sort::Name, "name", "Name"),
        (Sort::Uptime, "uptime", "Uptime"),
        (Sort::Changed, "changed", "Last change"),
    ];

    fn key(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(sort, _, _)| *sort == self)
            .map_or("status", |(_, key, _)| key)
    }
}

/// The statuses the list can be filtered by.
const STATUSES: [(&str, &str); 5] = [
    ("up", "Up"),
    ("down", "Down"),
    ("pending", "Pending"),
    ("paused", "Paused"),
    ("maint", "Maintenance"),
];

/// The list's filters, search and sort, from the query string.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ListQuery {
    pub statuses: Vec<&'static str>,
    pub q: String,
    pub tags: Vec<String>,
    pub sort: Sort,
    /// Grouping turned off.
    pub flat: bool,
}

impl ListQuery {
    pub(crate) fn parse(raw: Option<&str>) -> Self {
        let mut query = Self::default();
        for (key, value) in url::form_urlencoded::parse(raw.unwrap_or("").as_bytes()) {
            match &*key {
                "status" => {
                    if let Some((status, _)) = STATUSES.iter().find(|(s, _)| *s == value)
                        && !query.statuses.contains(status)
                    {
                        query.statuses.push(status);
                    }
                }
                "q" => query.q = value.trim().chars().take(200).collect(),
                "tag" if !value.is_empty() && query.tags.len() < 50 => {
                    if !query.tags.iter().any(|tag| *tag == value) {
                        query.tags.push(value.into_owned());
                    }
                }
                "sort" => {
                    query.sort = Sort::ALL
                        .iter()
                        .find(|(_, key, _)| *key == value)
                        .map_or(Sort::Status, |(sort, _, _)| *sort);
                }
                "flat" => query.flat = value == "1",
                _ => {}
            }
        }
        query
    }

    /// The query string, without `?`; empty for the defaults.
    pub(crate) fn encode(&self) -> String {
        let mut out = url::form_urlencoded::Serializer::new(String::new());
        for status in &self.statuses {
            out.append_pair("status", status);
        }
        if !self.q.is_empty() {
            out.append_pair("q", &self.q);
        }
        for tag in &self.tags {
            out.append_pair("tag", tag);
        }
        if self.sort != Sort::Status {
            out.append_pair("sort", self.sort.key());
        }
        if self.flat {
            out.append_pair("flat", "1");
        }
        out.finish()
    }

    fn href(&self) -> String {
        match self.encode() {
            query if query.is_empty() => "/".to_owned(),
            query => format!("/?{query}"),
        }
    }

    /// The link for a status chip: `None` is All.
    pub(crate) fn chip_href(&self, status: Option<&'static str>) -> String {
        let mut next = self.clone();
        next.statuses = status.into_iter().collect();
        next.href()
    }

    /// Whether a chip is the current filter.
    pub(crate) fn chip_current(&self, status: Option<&str>) -> bool {
        match status {
            None => self.statuses.is_empty(),
            Some(status) => self.statuses.len() == 1 && self.statuses[0] == status,
        }
    }

    pub(crate) fn sort_href(&self, key: &str) -> String {
        let mut next = self.clone();
        next.sort = Sort::ALL
            .iter()
            .find(|(_, k, _)| *k == key)
            .map_or(Sort::Status, |(sort, _, _)| *sort);
        next.href()
    }

    pub(crate) fn sorts(&self) -> Vec<(&'static str, &'static str, bool)> {
        Sort::ALL
            .iter()
            .map(|(sort, key, label)| (*key, *label, *sort == self.sort))
            .collect()
    }

    pub(crate) fn flat_href(&self) -> String {
        let mut next = self.clone();
        next.flat = !self.flat;
        next.href()
    }

    pub(crate) fn status_options(&self) -> Vec<(&'static str, &'static str, bool)> {
        STATUSES
            .iter()
            .map(|(key, label)| (*key, *label, self.statuses.contains(key)))
            .collect()
    }

    pub(crate) fn sort_key(&self) -> &'static str {
        self.sort.key()
    }

    /// The current sort's name, for the Sort menu's button.
    pub(crate) fn sort_label(&self) -> &'static str {
        Sort::ALL
            .iter()
            .find(|(sort, _, _)| *sort == self.sort)
            .map_or("Status", |(_, _, label)| *label)
    }

    /// Choices ticked in the Filter menu.
    pub(crate) fn menu_count(&self) -> usize {
        self.statuses.len() + self.tags.len()
    }

    /// The list without the Filter menu's choices. The search field has a
    /// clear button of its own.
    pub(crate) fn clear_href(&self) -> String {
        let mut next = self.clone();
        next.statuses.clear();
        next.tags.clear();
        next.href()
    }
}

/// A tag in the Tags filter and the bulk actions.
pub(crate) struct TagOption {
    pub id: u64,
    pub name: String,
    pub checked: bool,
}

/// A monitor that is down, for the incident banner over the table.
pub(crate) struct DownMonitor {
    pub id: u64,
    pub name: String,
    pub since: Option<When>,
}

/// How the monitors are doing, for the top of the dashboard: a sentence,
/// and a line under it for when none is down (otherwise their names).
fn headline(counts: &Counts) -> (String, String) {
    let Counts {
        all,
        up,
        down,
        pending,
        paused,
        maintenance,
    } = *counts;
    let sentence = match (all, down) {
        (0, _) => "No monitors yet".to_owned(),
        (_, 1) => "1 monitor is down".to_owned(),
        (_, 2..) => format!("{down} monitors are down"),
        (1, _) if up == 1 => "Your monitor is up".to_owned(),
        _ if up == all => format!("All {all} monitors are up"),
        _ if paused == all => "Everything is paused".to_owned(),
        _ if pending == all => "Waiting for the first checks".to_owned(),
        _ => "Nothing is down".to_owned(),
    };
    let detail = if all == 0 {
        "Add one, and hear about it the moment something breaks.".to_owned()
    } else if up == all {
        "This page refreshes by itself.".to_owned()
    } else {
        [
            (up, "up"),
            (maintenance, "in maintenance"),
            (pending, "waiting for a first check"),
            (paused, "paused"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, what)| format!("{count} {what}"))
        .collect::<Vec<_>>()
        .join(", ")
    };
    (sentence, detail)
}

/// The monitor table, inside the page and alone for polling.
pub(crate) struct Table {
    /// See [`headline`].
    pub headline: String,
    pub detail: String,
    /// Every monitor that is down, whatever the filters show.
    pub down: Vec<DownMonitor>,
    pub groups: Vec<Group>,
    /// Every group's id and name, in order, for "Move to group".
    pub group_names: Vec<(u64, String)>,
    pub grouped: bool,
    pub query: String,
    pub can_edit: bool,
    pub any: bool,
    /// The monitors' state for the aquarium, see [`Layout::sea`]. Counted
    /// over every monitor, whatever the filters.
    pub sea: &'static str,
}

impl Table {
    /// Whether the filters leave nothing to show.
    pub(crate) fn no_matches(&self) -> bool {
        self.groups.iter().all(|group| group.rows.is_empty())
    }
}

#[derive(Template)]
#[template(path = "dashboard_poll.html")]
struct TableFragment {
    counts: Counts,
    table: Table,
}

/// What an opened row shows, on its own.
#[derive(Template)]
#[template(path = "dashboard_row.html")]
struct RowFragment {
    row: Row,
    query: String,
    can_edit: bool,
}

/// The page that asks before monitors are deleted in bulk.
#[derive(Template)]
#[template(path = "dashboard_delete.html")]
struct ConfirmDelete {
    layout: Layout,
    /// Ids and names.
    monitors: Vec<(u64, String)>,
    /// The list to return to.
    back: String,
}

impl ConfirmDelete {
    /// How many monitors it lists by name.
    const NAMED: usize = 10;
}

#[derive(Template)]
#[template(path = "dashboard.html")]
struct Dashboard {
    layout: Layout,
    counts: Counts,
    filters: ListQuery,
    tags: Vec<TagOption>,
    /// Enabled channels, for the bulk action that adds one.
    channels: Vec<(u64, String)>,
    table: Table,
}

/// `GET /`: a status page when the request's host is a page's custom
/// hostname, otherwise the Monitors page.
pub(crate) async fn home(
    State(state): State<WebState>,
    mut parts: Parts,
) -> Result<Response, WebError> {
    if let Some(host) = custom_host(&state, &parts.headers) {
        return public::by_hostname(&state, &host, &parts.headers).await;
    }
    let user = match <SignedIn as axum::extract::FromRequestParts<WebState>>::from_request_parts(
        &mut parts, &state,
    )
    .await
    {
        Ok(user) => user,
        Err(redirect) => {
            if state.api().storage().count_users().await? == 0 {
                return Ok(Redirect::to("/setup").into_response());
            }
            return Ok(redirect);
        }
    };
    let filters = ListQuery::parse(parts.uri.query());
    let (table, counts, tags) = table(&state, &user, &filters, &parts.headers).await?;
    let mut layout = Layout::signed_in("Monitors", "monitors", &user);
    layout.sea = table.sea;
    let channels = state.api().storage().channels(user.account()).await?;
    html(&Dashboard {
        channels: channels
            .into_iter()
            .filter(|channel| channel.enabled)
            .map(|channel| (channel.id.get(), channel.name))
            .collect(),
        layout,
        counts,
        filters,
        tags,
        table,
    })
}

/// `GET /fragments/monitors`: the table and live status indicators. `open`
/// names the monitors whose details are showing, separated by dots, so that
/// only theirs are sent.
pub(crate) async fn rows(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Result<Response, WebError> {
    let filters = ListQuery::parse(query.as_deref());
    let (mut table, counts, _) = table(&state, &user, &filters, &headers).await?;
    let open = opened(query.as_deref());
    for row in table.groups.iter_mut().flat_map(|group| &mut group.rows) {
        row.open = open.contains(&row.id);
    }
    html(&TableFragment { table, counts })
}

/// The monitors in the refresh's `open` parameter.
fn opened(query: Option<&str>) -> HashSet<u64> {
    let mut open = HashSet::new();
    for (key, ids) in url::form_urlencoded::parse(query.unwrap_or("").as_bytes()) {
        if key == "open" {
            open.extend(ids.split('.').filter_map(|id| id.parse::<u64>().ok()));
        }
    }
    open
}

/// `GET /fragments/monitors/{id}`: what one row shows when it is opened. The
/// query is the list's, for its buttons to return to.
pub(crate) async fn row_details(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Result<Response, WebError> {
    let id = path_id(&id)?;
    let (table, _, _) = table(&state, &user, &ListQuery::default(), &headers).await?;
    let row = table
        .groups
        .into_iter()
        .flat_map(|group| group.rows)
        .find(|row| row.id == id)
        .ok_or_else(WebError::not_found)?;
    html(&RowFragment {
        row,
        query: ListQuery::parse(query.as_deref()).encode(),
        can_edit: table.can_edit,
    })
}

/// `POST /monitors/bulk`: pauses, resumes, deletes, moves to a group, tags
/// or adds an alert channel to the chosen monitors (`id`, repeated), then
/// returns to the list as it was (`return`). `action` is `pause`, `resume`,
/// `delete`, `group:{id}`, `group:none`, `tag:{id}`, `untag:{id}` or
/// `channel:{id}`. `delete` without `confirmed` deletes nothing and answers
/// with the page that asks.
pub(crate) async fn bulk(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let mut ids = Vec::new();
    let mut action = String::new();
    let mut back = String::new();
    let mut confirmed = false;
    for (key, value) in url::form_urlencoded::parse(&body) {
        match &*key {
            "id" => {
                let id = value
                    .parse::<u64>()
                    .map_err(|_| WebError::bad_request("an id is not a number"))?;
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
            "action" => action = value.into_owned(),
            "return" => back = value.into_owned(),
            "confirmed" => confirmed = value == "1",
            _ => {}
        }
    }
    if ids.is_empty() {
        return Err(WebError::bad_request("choose at least one monitor"));
    }
    if ids.len() > MAX_BULK {
        return Err(WebError::bad_request(format!(
            "choose at most {MAX_BULK} monitors at once"
        )));
    }
    // Every id must be one of the account's monitors before anything
    // changes, so a stale or foreign id changes nothing.
    let mut owned: HashMap<u64, String> = state
        .api()
        .storage()
        .monitors(user.account())
        .await?
        .into_iter()
        .map(|record| (record.monitor.id.get(), record.monitor.name))
        .collect();
    if ids.iter().any(|id| !owned.contains_key(id)) {
        return Err(WebError::not_found());
    }
    let back = safe_next(Some(&back));
    let back = if back == "/" || back.starts_with("/?") {
        back
    } else {
        "/"
    };
    if action == "delete" && !confirmed {
        let monitors: Vec<_> = ids
            .into_iter()
            .filter_map(|id| Some((id, owned.remove(&id)?)))
            .collect();
        let title = match monitors.len() {
            1 => "Delete this monitor?".to_owned(),
            count => format!("Delete {count} monitors?"),
        };
        return html(&ConfirmDelete {
            layout: Layout::signed_in(title, "monitors", &user),
            monitors,
            back: back.to_owned(),
        });
    }
    let storage = state.api().storage();
    let account = user.account();
    let now = state.api().now();
    let monitors: Vec<MonitorId> = ids.into_iter().map(MonitorId).collect();
    let label = |prefix: &str| -> Result<Option<u64>, WebError> {
        match action.strip_prefix(prefix) {
            None => Ok(None),
            Some(id) => id
                .parse()
                .map(Some)
                .map_err(|_| WebError::bad_request("unknown action")),
        }
    };
    let done = match action.as_str() {
        "pause" | "resume" => {
            let pause = action == "pause";
            for id in &monitors {
                actions::set_paused(state.api(), &user, *id, pause).await?;
            }
            if pause {
                "monitors-paused"
            } else {
                "monitors-resumed"
            }
        }
        "delete" => {
            for id in &monitors {
                actions::delete_monitor(state.api(), &user, *id).await?;
            }
            "monitors-deleted"
        }
        "group:none" => {
            storage
                .set_monitors_group(account, &monitors, None, now)
                .await?;
            "monitors-ungrouped"
        }
        _ => {
            if let Some(group) = label("group:")? {
                storage
                    .set_monitors_group(account, &monitors, Some(MonitorGroupId(group)), now)
                    .await?;
                "monitors-grouped"
            } else if let Some(tag) = label("tag:")? {
                storage.tag_monitors(account, &monitors, TagId(tag)).await?;
                "monitors-tagged"
            } else if let Some(tag) = label("untag:")? {
                storage
                    .untag_monitors(account, &monitors, TagId(tag))
                    .await?;
                "monitors-untagged"
            } else if let Some(channel) = label("channel:")? {
                // The account's own, before any monitor changes.
                let channel = storage.channel(account, ChannelId(channel)).await?.id;
                super::channels::alert_for(&state, &user, channel, &monitors).await?;
                "monitors-alerting"
            } else {
                return Err(WebError::bad_request("unknown action"));
            }
        }
    };
    Ok(said_of(
        see_other(&headers, back),
        done,
        monitors.len() as u64,
    ))
}

/// The request's host, lowercased and without a port, when it is not the
/// service's own host: a candidate custom status-page hostname.
pub(crate) fn custom_host(state: &WebState, headers: &HeaderMap) -> Option<String> {
    let host = headers.get(axum::http::header::HOST)?.to_str().ok()?;
    let host = match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host,
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let own = state
        .api()
        .config()
        .base_url
        .host_str()
        .map(|own| own.trim_end_matches('.').to_ascii_lowercase());
    // IP addresses and single labels such as `localhost` are never status
    // page hostnames.
    let possible = host.contains('.')
        && !host.starts_with('[')
        && host.parse::<std::net::IpAddr>().is_err()
        && own.as_deref() != Some(host.as_str());
    possible.then_some(host)
}

/// The monitors in a maintenance window now.
pub(crate) async fn in_maintenance(
    state: &WebState,
    account: AccountId,
    now: Timestamp,
) -> Result<HashSet<MonitorId>, WebError> {
    Ok(state
        .api()
        .storage()
        .monitors_in_maintenance(account, now)
        .await?
        .into_iter()
        .collect())
}

/// A monitor's status as the dashboard shows it: in maintenance while a
/// current window covers it (unless paused), otherwise its own status.
fn status_view(
    record: &MonitorRecord,
    state: Option<&MonitorState>,
    maintenance: &HashSet<MonitorId>,
) -> StatusView {
    if maintenance.contains(&record.monitor.id) && !record.monitor.paused {
        StatusView::MAINTENANCE
    } else {
        StatusView::of(status_of(record, state))
    }
}

/// The account's sea for the favicon, see
/// [`crate::layout::sea`]: counted over every monitor as the dashboard
/// counts them, from three storage reads whatever the number of monitors.
pub(crate) async fn account_sea(
    state: &WebState,
    account: AccountId,
) -> Result<&'static str, WebError> {
    let storage = state.api().storage();
    let records = storage.monitors(account).await?;
    let states = states(storage.as_ref(), account).await?;
    let maintenance = in_maintenance(state, account, state.api().now()).await?;
    let (mut down, mut maint) = (0, 0);
    for record in &records {
        match status_view(record, states.get(&record.monitor.id), &maintenance).class {
            "down" => down += 1,
            "maint" => maint += 1,
            _ => {}
        }
    }
    Ok(crate::layout::sea(down, maint))
}

/// Builds the table, the status counts and the tag filter for a view, with
/// a fixed number of storage reads however many monitors there are.
async fn table(
    state: &WebState,
    user: &SignedIn,
    filters: &ListQuery,
    headers: &HeaderMap,
) -> Result<(Table, Counts, Vec<TagOption>), WebError> {
    let storage = state.api().storage();
    let account = user.account();
    let now = state.api().now();
    let records = storage.monitors(account).await?;
    let states = states(storage.as_ref(), account).await?;
    let mut summaries: HashMap<MonitorId, MonitorSummary> = storage
        .monitor_summaries(account, strip::STRIP_CHECKS as u32, now)
        .await?
        .into_iter()
        .map(|summary| (summary.monitor, summary))
        .collect();
    let groups: Vec<(u64, String)> = storage
        .groups(account)
        .await?
        .into_iter()
        .map(|group| (group.id.get(), group.name))
        .collect();
    let all_tags = storage.tags(account).await?;
    let tag_names: HashMap<TagId, &str> = all_tags
        .iter()
        .map(|tag| (tag.id, tag.name.as_str()))
        .collect();
    let mut tags: HashMap<MonitorId, Vec<String>> = HashMap::new();
    for (monitor, tag) in storage.monitor_tags(account).await? {
        if let Some(name) = tag_names.get(&tag) {
            tags.entry(monitor).or_default().push((*name).to_owned());
        }
    }
    let maintenance = in_maintenance(state, account, now).await?;

    let mut counts = Counts {
        all: records.len(),
        ..Counts::default()
    };
    let mut rows = Vec::with_capacity(records.len());
    for record in &records {
        let id = record.monitor.id;
        let monitor_state = states.get(&id);
        let status = status_view(record, monitor_state, &maintenance);
        match status.class {
            "up" => counts.up += 1,
            "down" => counts.down += 1,
            "paused" => counts.paused += 1,
            "maint" => counts.maintenance += 1,
            _ => counts.pending += 1,
        }
        let mut row = row(record, monitor_state, status, summaries.remove(&id), now);
        row.tags = tags.remove(&id).unwrap_or_default();
        rows.push(row);
    }

    let any = !rows.is_empty();
    let down = rows
        .iter()
        .filter(|row| row.status.class == "down")
        .map(|row| DownMonitor {
            id: row.id,
            name: row.name.clone(),
            since: row.changed_at.map(|at| When::of(now, at)),
        })
        .collect();
    let q = filters.q.to_lowercase();
    rows.retain(|row| {
        (filters.statuses.is_empty() || filters.statuses.contains(&row.status.class))
            && (q.is_empty() || row.search.contains(&q))
            && filters
                .tags
                .iter()
                .all(|tag| row.tags.iter().any(|t| t.eq_ignore_ascii_case(tag)))
    });
    sort(&mut rows, filters.sort);

    let collapsed = collapsed_groups(headers);
    let group_names = groups;
    let groups = group(rows, &group_names, !filters.flat, &collapsed);
    let grouped = groups.iter().any(|group| group.header);
    let tags = all_tags
        .into_iter()
        .map(|tag| TagOption {
            checked: filters
                .tags
                .iter()
                .any(|t| t.eq_ignore_ascii_case(&tag.name)),
            id: tag.id.get(),
            name: tag.name,
        })
        .collect();
    let (headline, detail) = headline(&counts);
    Ok((
        Table {
            headline,
            detail,
            down,
            groups,
            group_names,
            grouped,
            query: filters.encode(),
            can_edit: crate::layout::can_edit(user),
            any,
            sea: crate::layout::sea(counts.down, counts.maintenance),
        },
        counts,
        tags,
    ))
}

fn row(
    record: &MonitorRecord,
    monitor_state: Option<&MonitorState>,
    status: StatusView,
    summary: Option<MonitorSummary>,
    now: Timestamp,
) -> Row {
    let monitor = &record.monitor;
    let (day, month, avg, recent, alerts) = match summary {
        Some(summary) => (
            summary.uptime_24h,
            summary.uptime_30d,
            summary.latency_avg_24h,
            summary.recent,
            summary.alerts_enabled,
        ),
        None => Default::default(),
    };
    let recent: Vec<StripCheck> = recent
        .iter()
        .map(|check| StripCheck {
            at: check.at,
            kind: match check.status {
                CheckStatus::Up => CheckKind::Up,
                CheckStatus::Down => CheckKind::Down,
                CheckStatus::Maintenance => CheckKind::Maintenance,
            },
            latency: check.latency,
            detail: None,
        })
        .collect();
    let changed_at = monitor_state
        .and_then(|state| state.since)
        .filter(|_| !monitor.paused);
    let target = target(&monitor.check);
    Row {
        id: monitor.id.get(),
        search: format!("{}\n{}", monitor.name, target).to_lowercase(),
        name: monitor.name.clone(),
        status,
        alerts,
        tags: Vec::new(),
        strip: strip::strip(&recent),
        day: Pct::of(day),
        month: Pct::of(month),
        avg: avg
            .filter(|_| monitor.check.is_active())
            .map(format::ms_number),
        changed: changed_at.map(|at| When::of(now, at)),
        open: false,
        day_ratio: day.ratio(),
        changed_at,
        day_uptime: day,
        group: record.group.map(|group| group.get()),
    }
}

fn status_rank(status: &str) -> u8 {
    match status {
        "down" => 0,
        "pending" => 1,
        "maint" => 2,
        "up" => 3,
        _ => 4,
    }
}

fn sort(rows: &mut [Row], sort: Sort) {
    let by_name = |a: &Row, b: &Row| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then(a.id.cmp(&b.id))
    };
    match sort {
        Sort::Status => rows.sort_by(|a, b| {
            status_rank(a.status.class)
                .cmp(&status_rank(b.status.class))
                .then_with(|| by_name(a, b))
        }),
        Sort::Name => rows.sort_by(by_name),
        Sort::Uptime => rows.sort_by(|a, b| {
            let key = |row: &Row| row.day_ratio.unwrap_or(2.0);
            key(a).total_cmp(&key(b)).then_with(|| by_name(a, b))
        }),
        Sort::Changed => {
            rows.sort_by(|a, b| b.changed_at.cmp(&a.changed_at).then_with(|| by_name(a, b)))
        }
    }
}

/// The groups remembered as collapsed, from the `uf_collapsed` cookie:
/// keys separated by dots.
fn collapsed_groups(headers: &HeaderMap) -> HashSet<String> {
    theme::cookie(headers, theme::COLLAPSED_COOKIE)
        .unwrap_or("")
        .split('.')
        .filter(|key| !key.is_empty() && key.len() <= 24)
        .take(200)
        .map(str::to_owned)
        .collect()
}

/// Splits sorted rows into the account's groups, in the groups' order,
/// with ungrouped monitors last. Without grouping, or when no monitor is
/// grouped, everything is one headerless group.
fn group(
    rows: Vec<Row>,
    groups: &[(u64, String)],
    grouped: bool,
    collapsed: &HashSet<String>,
) -> Vec<Group> {
    let any_grouped = rows.iter().any(|row| row.group.is_some());
    if !grouped || !any_grouped {
        return vec![make_group(
            "all".to_owned(),
            String::new(),
            false,
            rows,
            false,
        )];
    }
    let mut by_group: HashMap<Option<u64>, Vec<Row>> = HashMap::new();
    for row in rows {
        by_group.entry(row.group).or_default().push(row);
    }
    let mut out = Vec::new();
    for (id, name) in groups {
        if let Some(rows) = by_group.remove(&Some(*id)) {
            let key = format!("g{id}");
            let folded = collapsed.contains(&key);
            out.push(make_group(key, name.clone(), true, rows, folded));
        }
    }
    if let Some(rows) = by_group.remove(&None) {
        let folded = collapsed.contains("none");
        out.push(make_group(
            "none".to_owned(),
            "Ungrouped".to_owned(),
            true,
            rows,
            folded,
        ));
    }
    out
}

fn make_group(key: String, name: String, header: bool, rows: Vec<Row>, collapsed: bool) -> Group {
    let count = |class: &str| rows.iter().filter(|row| row.status.class == class).count();
    let (down, pending, paused, maint) = (
        count("down"),
        count("pending"),
        count("paused"),
        count("maint"),
    );
    let uptime = rows.iter().fold(Uptime::default(), |sum, row| Uptime {
        checks: sum.checks + row.day_uptime.checks,
        up: sum.up + row.day_uptime.up,
    });
    let (dot, state, state_class) = if down > 0 {
        ("down", format!("{down} down"), "t-down")
    } else if pending > 0 {
        ("pending", format!("{pending} pending"), "t-pending")
    } else if maint > 0 {
        ("maint", format!("{maint} in maintenance"), "t-maint")
    } else if paused == rows.len() && !rows.is_empty() {
        ("paused", "paused".to_owned(), "")
    } else {
        ("up", "all up".to_owned(), "")
    };
    Group {
        key,
        name,
        header,
        dot,
        state,
        state_class,
        uptime: Pct::of(uptime),
        collapsed: collapsed && header,
        rows,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_round_trip() {
        let query = ListQuery::parse(Some(
            "status=down&status=bogus&status=down&q=+api+&tag=prod&tag=prod&sort=uptime&flat=1",
        ));
        assert_eq!(query.statuses, vec!["down"]);
        assert_eq!(query.q, "api");
        assert_eq!(query.tags, vec!["prod"]);
        assert_eq!(query.sort, Sort::Uptime);
        assert!(query.flat);
        assert_eq!(
            query.encode(),
            "status=down&q=api&tag=prod&sort=uptime&flat=1"
        );
        assert_eq!(ListQuery::parse(Some(&query.encode())), query);
        assert_eq!(ListQuery::parse(None).encode(), "");
        assert_eq!(query.chip_href(None), "/?q=api&tag=prod&sort=uptime&flat=1");
        assert!(query.chip_current(Some("down")));
        assert_eq!(
            ListQuery::default().sort_href("name"),
            "/?sort=name".to_owned()
        );
        assert_eq!(ListQuery::default().sort_href("status"), "/");
    }
}
