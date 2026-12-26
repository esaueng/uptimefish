//! The Monitors page: every monitor under its group, with a strip of its
//! recent checks, 24-hour and 30-day uptime, average response time and
//! when its status last changed. Filters, search and sorting are query
//! parameters ([`query`]), so every view has a URL; the table refreshes
//! itself by polling a fragment with the same parameters. A row's details
//! are sent when it is opened.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use askama::Template;
use axum::extract::{Path, RawQuery, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Redirect, Response};
use uptimefish_api::actions;
use uptimefish_core::{Check, MonitorId, MonitorState, Timestamp};
use uptimefish_storage::{
    AccountId, ChannelId, CheckStatus, IncidentFilter, IncidentRecord, MonitorGroupId,
    MonitorRecord, MonitorSummary, Page, TagId, TimeRange, Uptime,
};

use self::query::{Active, Column, Facet, KINDS, ListQuery, Sort, kind_key};
use super::monitors::path_id;
use super::{StatusView, html, public, states, status_of};
use crate::auth::{SignedIn, safe_next};
use crate::checks;
use crate::error::{self, WebError};
use crate::format;
use crate::forms::monitor::{kind_label, target};
use crate::layout::{self, Layout};
use crate::notice::{self, Notice};
use crate::state::WebState;
use crate::strip::{self, CheckKind, Strip, StripCheck};
use crate::theme;

pub(crate) mod query;

/// Most monitors one bulk action changes.
const MAX_BULK: usize = 500;
/// The spans of the list's two uptime figures.
const DAY: Duration = Duration::from_secs(86_400);
const MONTH: Duration = Duration::from_secs(30 * 86_400);
/// Most outages read to work out how long heartbeats were down.
const MAX_OUTAGES: u32 = 1_000;

/// A percentage cell: the text and a class that flags low values.
pub(crate) struct Pct {
    pub text: String,
    /// `""`, `low` (under 99.5%) or `bad` (under 95%).
    pub class: &'static str,
}

impl Pct {
    pub(crate) fn of(uptime: Uptime) -> Self {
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
    /// `HTTP`, `TCP` and so on.
    pub kind: &'static str,
    /// What it checks.
    pub target: String,
    /// The target for a narrow cell: an address without `https://`.
    pub brief: String,
    /// The target, when it is a page a browser can open.
    pub link: Option<String>,
    /// Why it is down, while it is.
    pub cause: Option<String>,
    /// Nobody is told when it goes down, though others have alerts.
    pub unwatched: bool,
    pub paused: bool,
    /// Whether "Check now" works for it, see [`checks::can_check`].
    pub checkable: bool,
    pub every: String,
    pub last: Option<LastCheck>,
    /// A heartbeat whose pings are not on record, only the misses: checks
    /// could not tell how it does, so its last ping stands in for them.
    pub pings: bool,
    pub tags: Vec<String>,
    pub strip: Strip,
    pub day: Pct,
    pub month: Pct,
    pub avg: Option<String>,
    pub changed: Option<When>,
    /// Whether an enabled channel alerts for it.
    pub alerts: bool,
    /// Whether its details show.
    pub open: bool,
    /// For sorting and filtering.
    day_ratio: Option<f64>,
    month_ratio: Option<f64>,
    latency: Option<Duration>,
    changed_at: Option<Timestamp>,
    day_uptime: Uptime,
    group: Option<u64>,
    kind_key: &'static str,
    location: Option<u64>,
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

/// A monitor's newest check.
pub(crate) struct LastCheck {
    pub at: When,
    /// "up in 127 ms"; empty for a ping, which only arrives.
    pub words: String,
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

/// How many monitors have each status.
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
    fn of<'a>(rows: impl Iterator<Item = &'a Row>) -> Self {
        let mut counts = Self::default();
        for row in rows {
            counts.all += 1;
            match row.status.class {
                "up" => counts.up += 1,
                "down" => counts.down += 1,
                "paused" => counts.paused += 1,
                "maint" => counts.maintenance += 1,
                _ => counts.pending += 1,
            }
        }
        counts
    }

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
    pub columns: Vec<Column>,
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
        self.shown() == 0
    }

    /// Monitors the filters leave.
    pub(crate) fn shown(&self) -> usize {
        self.groups.iter().map(|group| group.rows.len()).sum()
    }
}

/// Everything a view of the list shows.
struct View {
    table: Table,
    /// Every monitor there is.
    all: usize,
    /// Those that the filters other than the status leave.
    counts: Counts,
    facets: Vec<Facet>,
    active: Vec<Active>,
    /// Every group's and tag's id and name, for the bulk actions.
    groups: Vec<(u64, String)>,
    tags: Vec<(u64, String)>,
    /// No channel alerts for any monitor.
    silent: bool,
}

#[derive(Template)]
#[template(path = "dashboard_poll.html")]
struct TableFragment {
    counts: Counts,
    filtered: bool,
    table: Table,
}

/// What an opened row shows, on its own.
#[derive(Template)]
#[template(path = "dashboard_row.html")]
struct RowFragment {
    row: Row,
    can_edit: bool,
}

/// The page that asks before monitors are deleted in bulk.
#[derive(Template)]
#[template(path = "dashboard_delete.html")]
struct ConfirmDelete {
    layout: Layout,
    /// Ids and names.
    monitors: Vec<(MonitorId, String)>,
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
    /// Every monitor there is.
    all: usize,
    counts: Counts,
    filters: ListQuery,
    facets: Vec<Facet>,
    active: Vec<Active>,
    groups: Vec<(u64, String)>,
    tags: Vec<(u64, String)>,
    /// There are channels, but every one is off.
    channels_off: bool,
    /// Enabled channels, for the bulk action that adds one.
    channels: Vec<(u64, String)>,
    /// No channel alerts for any monitor, which is worth saying once.
    silent: bool,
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
    let view = view(&state, &user, &filters, &parts.headers).await?;
    let mut layout = Layout::signed_in("Monitors", "monitors", &user);
    layout.sea = view.table.sea;
    let channels = state.api().storage().channels(user.account()).await?;
    html(&Dashboard {
        channels_off: !channels.is_empty() && channels.iter().all(|channel| !channel.enabled),
        channels: channels
            .into_iter()
            .filter(|channel| channel.enabled)
            .map(|channel| (channel.id.get(), channel.name))
            .collect(),
        layout,
        all: view.all,
        counts: view.counts,
        filters,
        facets: view.facets,
        active: view.active,
        groups: view.groups,
        tags: view.tags,
        silent: view.silent,
        table: view.table,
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
    let mut view = view(&state, &user, &filters, &headers).await?;
    let open = opened(query.as_deref());
    let rows = view.table.groups.iter_mut();
    for row in rows.flat_map(|group| &mut group.rows) {
        row.open = open.contains(&row.id);
    }
    html(&TableFragment {
        filtered: filters.is_filtered(),
        table: view.table,
        counts: view.counts,
    })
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

/// `GET /fragments/monitors/{id}`: what one row shows when it is opened.
pub(crate) async fn row_details(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, WebError> {
    let id = path_id(&id)?;
    let table = view(&state, &user, &ListQuery::default(), &headers)
        .await?
        .table;
    let row = table
        .groups
        .into_iter()
        .flat_map(|group| group.rows)
        .find(|row| row.id == id)
        .ok_or_else(WebError::not_found)?;
    html(&RowFragment {
        row,
        can_edit: table.can_edit,
    })
}

/// `POST /monitors/bulk`: checks, pauses, resumes, deletes, moves to a
/// group, tags or adds an alert channel to the chosen monitors (`id`,
/// repeated), then says so, and returns to the list as it was (`return`)
/// unless a script asked to stay. `action` is `check`, `pause`, `resume`,
/// `delete`, `group:{id}`, `group:none`, `tag:{id}`, `untag:{id}` or
/// `channel:{id}`; `do`, which the bar's own buttons send, outranks it, as
/// the menu beside them is always part of the form. `delete` without
/// `confirmed` deletes nothing and answers with the page that asks.
pub(crate) async fn bulk(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, WebError> {
    let asked = match Bulk::read(&state, &user, &body).await {
        Ok(asked) => asked,
        Err(error) => return notice::respond(&state, &headers, "/", Err(error)),
    };
    if asked.action == "delete" && !asked.confirmed {
        // A step of its own, so that Back returns to the list.
        let back = HeaderValue::from_str(&asked.back);
        let mut page = html(&asked.question(&user))?;
        if let Ok(back) = back {
            page.headers_mut().insert("hx-push-url", back);
        }
        return Ok(page);
    }
    let done = asked.run(&state, &user).await;
    notice::respond(&state, &headers, &asked.back, done)
}

/// What [`bulk`] was asked to do.
struct Bulk {
    /// The chosen monitors' ids and names, all of them the account's.
    monitors: Vec<(MonitorId, String)>,
    action: String,
    /// The view of the list to return to.
    back: String,
    confirmed: bool,
}

impl Bulk {
    async fn read(state: &WebState, user: &SignedIn, body: &[u8]) -> Result<Self, WebError> {
        user.require_admin()?;
        let mut ids = Vec::new();
        let mut chosen = String::new();
        let mut button = None;
        let mut back = None;
        let mut confirmed = false;
        for (key, value) in url::form_urlencoded::parse(body) {
            match &*key {
                "id" => {
                    let id = value
                        .parse::<u64>()
                        .map_err(|_| WebError::bad_request("an id is not a number"))?;
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
                "action" => chosen = value.into_owned(),
                "do" => button = Some(value.into_owned()),
                "return" => back = Some(value),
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
        let monitors = ids
            .into_iter()
            .map(|id| Some((MonitorId(id), owned.remove(&id)?)))
            .collect::<Option<_>>()
            .ok_or_else(WebError::not_found)?;
        Ok(Self {
            monitors,
            action: button.unwrap_or(chosen),
            // Back to a view of the list, never anywhere else.
            back: match safe_next(back.as_deref()) {
                path if path.starts_with("/?") => path.to_owned(),
                _ => "/".to_owned(),
            },
            confirmed,
        })
    }

    /// The page that asks before a Delete.
    fn question(self, user: &SignedIn) -> ConfirmDelete {
        let title = match self.monitors.len() {
            1 => "Delete this monitor?".to_owned(),
            count => format!("Delete {count} monitors?"),
        };
        ConfirmDelete {
            layout: Layout::signed_in(title, "monitors", user),
            monitors: self.monitors,
            back: self.back,
        }
    }

    /// Does it, and says what it did.
    async fn run(&self, state: &WebState, user: &SignedIn) -> Result<Notice, WebError> {
        let storage = state.api().storage();
        let account = user.account();
        let now = state.api().now();
        let monitors: Vec<MonitorId> = self.monitors.iter().map(|(id, _)| *id).collect();
        let some = match self.monitors.as_slice() {
            [(_, name)] => name.clone(),
            several => format!("{} monitors", several.len()),
        };
        let label = |prefix: &str| -> Result<Option<u64>, WebError> {
            match self.action.strip_prefix(prefix) {
                None => Ok(None),
                Some(id) => id
                    .parse()
                    .map(Some)
                    .map_err(|_| WebError::bad_request("unknown action")),
            }
        };
        Ok(match self.action.as_str() {
            "check" => checks::request(state, user, &monitors).await?,
            "pause" | "resume" => {
                for id in &monitors {
                    actions::set_paused(state.api(), user, *id, self.action == "pause").await?;
                }
                Notice::good(if self.action == "pause" {
                    format!("Paused {some}.")
                } else {
                    checks::soon(state, user, monitors);
                    format!("Resumed {some}.")
                })
                .checking(self.action == "resume")
            }
            "delete" => {
                for id in &monitors {
                    actions::delete_monitor(state.api(), user, *id).await?;
                }
                Notice::good(format!("Deleted {some}."))
            }
            "group:none" => {
                storage
                    .set_monitors_group(account, &monitors, None, now)
                    .await?;
                Notice::good(format!("Took {some} out of any group."))
            }
            _ => {
                if let Some(group) = label("group:")? {
                    storage
                        .set_monitors_group(account, &monitors, Some(MonitorGroupId(group)), now)
                        .await?;
                    Notice::good(format!("Moved {some} to the group."))
                } else if let Some(tag) = label("tag:")? {
                    storage.tag_monitors(account, &monitors, TagId(tag)).await?;
                    Notice::good(format!("Tagged {some}."))
                } else if let Some(tag) = label("untag:")? {
                    storage
                        .untag_monitors(account, &monitors, TagId(tag))
                        .await?;
                    Notice::good(format!("Took the tag off {some}."))
                } else if let Some(channel) = label("channel:")? {
                    // The account's own, before any monitor changes.
                    let channel = storage.channel(account, ChannelId(channel)).await?;
                    super::channels::alert_for(state, user, channel.id, &monitors).await?;
                    if channel.enabled {
                        Notice::good(format!("{} now alerts for {some}.", channel.name))
                    } else {
                        Notice::info(format!(
                            "{} is set for {some}, but it is off: nothing is sent until it is on.",
                            channel.name
                        ))
                    }
                } else {
                    return Err(WebError::bad_request("unknown action"));
                }
            }
        })
    }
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
pub(super) fn status_view(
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

/// Why each monitor with an outage under way went down.
async fn open_causes(
    state: &WebState,
    account: AccountId,
) -> Result<HashMap<MonitorId, String>, WebError> {
    let open = IncidentFilter {
        open: Some(true),
        ..IncidentFilter::default()
    };
    Ok(state
        .api()
        .storage()
        // One per monitor that is down, so this page holds them all.
        .filtered_incidents(account, &open, Page::first(u32::MAX))
        .await?
        .into_iter()
        .map(|record| {
            let incident = record.incident;
            (
                incident.monitor,
                error::headline(&incident.cause.to_string()),
            )
        })
        .collect())
}

/// The time up to now.
fn last(span: Duration, now: Timestamp) -> TimeRange {
    let millis = i64::try_from(span.as_millis()).unwrap_or(i64::MAX);
    let from = now.as_unix_millis().saturating_sub(millis);
    TimeRange::new(Timestamp::from_unix_millis(from), now)
}

/// Whether a monitor's checks say nothing about how it does: a heartbeat's
/// pings are not stored, only the ones that did not come.
fn misses_only(record: &MonitorRecord, summary: &MonitorSummary) -> bool {
    matches!(record.monitor.check, Check::Heartbeat(_))
        && summary.uptime_30d.up == 0
        && !summary
            .recent
            .iter()
            .any(|check| check.status == CheckStatus::Up)
}

/// Uptime by the clock, as the monitor's own page has it, for one whose
/// checks are [`misses_only`]. `outages` are its own of the last 30 days;
/// if they are not all there, it has no figure rather than a wrong one.
fn count_time(
    record: &MonitorRecord,
    state: Option<&MonitorState>,
    summary: &mut MonitorSummary,
    outages: &[IncidentRecord],
    complete: bool,
    now: Timestamp,
) {
    let figure = |span| {
        if !complete {
            return Uptime::default();
        }
        let Some(period) = super::monitors::watched(record, state, last(span, now)) else {
            return Uptime::default();
        };
        let down = super::monitors::downtime(outages, period);
        let time = super::monitors::time_up(record, period, down, !outages.is_empty());
        // A minute weighs as much as a check a minute in a group's figure.
        let minutes = |millis: u64| millis / 60_000;
        Uptime {
            checks: minutes(time.checks),
            up: minutes(time.up),
        }
    };
    summary.uptime_24h = figure(DAY);
    summary.uptime_30d = figure(MONTH);
}

/// Builds the table, the status counts and the filters' choices for a view,
/// with a fixed number of storage reads however many monitors there are.
async fn view(
    state: &WebState,
    user: &SignedIn,
    filters: &ListQuery,
    headers: &HeaderMap,
) -> Result<View, WebError> {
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
    let mut causes = open_causes(state, account).await?;
    // Names for the "Runs from" filter, shown once an agent runs something.
    let agents: Vec<(u64, String)> =
        if layout::agents_enabled() && records.iter().any(|record| record.location.is_some()) {
            storage
                .agents(account)
                .await?
                .into_iter()
                .map(|agent| (agent.id.get(), agent.name))
                .collect()
        } else {
            Vec::new()
        };

    // Outages of the heartbeats that only have those on record.
    let mut missed: HashMap<MonitorId, Vec<IncidentRecord>> = HashMap::new();
    let mut missed_all = true;
    let jobs: HashSet<MonitorId> = records
        .iter()
        .filter(|record| {
            let summary = summaries.get(&record.monitor.id);
            summary.is_some_and(|summary| misses_only(record, summary))
        })
        .map(|record| record.monitor.id)
        .collect();
    if !jobs.is_empty() {
        let lately = IncidentFilter {
            since: Some(last(MONTH, now).from),
            // Outages of the others must not use up the limit.
            monitors: jobs.iter().copied().collect(),
            ..IncidentFilter::default()
        };
        let outages = storage
            .filtered_incidents(account, &lately, Page::first(MAX_OUTAGES))
            .await?;
        missed_all = outages.len() < MAX_OUTAGES as usize;
        for outage in outages {
            missed
                .entry(outage.incident.monitor)
                .or_default()
                .push(outage);
        }
    }

    let mut rows = Vec::with_capacity(records.len());
    for record in &records {
        let id = record.monitor.id;
        let monitor_state = states.get(&id);
        let status = status_view(record, monitor_state, &maintenance);
        let mut summary = summaries.remove(&id);
        let pings = jobs.contains(&id);
        if let Some(summary) = summary.as_mut().filter(|_| pings) {
            let own = missed.remove(&id).unwrap_or_default();
            count_time(record, monitor_state, summary, &own, missed_all, now);
        }
        let mut row = row(record, monitor_state, status, summary, pings, now);
        row.tags = tags.remove(&id).unwrap_or_default();
        row.cause = causes.remove(&id).filter(|_| status.class == "down");
        let group = groups.iter().find(|(id, _)| Some(*id) == row.group);
        for words in row.tags.iter().chain(group.map(|(_, name)| name)) {
            row.search.push('\n');
            row.search.push_str(&words.to_lowercase());
        }
        rows.push(row);
    }

    let counts = Counts::of(rows.iter());
    let any = !rows.is_empty();
    let silent = any && rows.iter().all(|row| !row.alerts);
    for row in &mut rows {
        row.unwatched = !silent && !row.alerts && !row.paused;
    }
    let down = rows
        .iter()
        .filter(|row| row.status.class == "down")
        .map(|row| DownMonitor {
            id: row.id,
            name: row.name.clone(),
            since: row.changed_at.map(|at| When::of(now, at)),
        })
        .collect();
    let words: Vec<String> = filters
        .q
        .split_whitespace()
        .map(str::to_lowercase)
        .collect();
    let facets = facets(filters, &words, &rows, &groups, &all_tags, &agents);
    let active = filters.active(&facets);
    let sea = layout::sea(counts.down, counts.maintenance);
    let (headline, detail) = headline(&counts);
    let left = Counts::of(
        rows.iter()
            .filter(|row| matches(row, filters, &words, "status")),
    );
    rows.retain(|row| matches(row, filters, &words, ""));
    sort(&mut rows, filters.sort, filters.reversed);

    // A match in a group that is folded away would look like none.
    let collapsed = if filters.is_filtered() {
        HashSet::new()
    } else {
        collapsed_groups(headers)
    };
    let shown = group(rows, &groups, !filters.flat, &collapsed);
    Ok(View {
        table: Table {
            headline,
            detail,
            down,
            grouped: shown.iter().any(|group| group.header),
            groups: shown,
            columns: filters.columns(),
            query: filters.encode(),
            can_edit: layout::can_edit(user),
            any,
            sea,
        },
        all: counts.all,
        counts: left,
        facets,
        active,
        groups,
        tags: all_tags
            .into_iter()
            .map(|tag| (tag.id.get(), tag.name))
            .collect(),
        silent,
    })
}

/// Whether the filters keep a row, leaving out the ones of the kind
/// `but`: how many monitors a choice would show depends on every other kind
/// of choice made, not on its own. Choices of one kind widen it (any of
/// these types), except tags, which narrow it (all of these tags), and each
/// kind narrows the others.
fn matches(row: &Row, filters: &ListQuery, words: &[String], but: &str) -> bool {
    let place = |id: Option<u64>, none: &str| id.map_or_else(|| none.to_owned(), |n| n.to_string());
    (but == "status" || filters.statuses.is_empty() || filters.statuses.contains(&row.status.class))
        && (but == "type" || filters.kinds.is_empty() || filters.kinds.contains(&row.kind_key))
        && (but == "group"
            || filters.groups.is_empty()
            || filters.groups.contains(&place(row.group, "none")))
        && (but == "from"
            || filters.from.is_empty()
            || filters.from.contains(&place(row.location, "server")))
        && (but == "alerts" || !filters.silent || !row.alerts)
        && words.iter().all(|word| row.search.contains(word))
        && filters
            .tags
            .iter()
            .all(|tag| row.tags.iter().any(|t| t.eq_ignore_ascii_case(tag)))
}

/// The Filter menu: each kind of choice with how many monitors it would
/// leave beside the other filters in use. What no monitor has is left out,
/// and so are kinds that could not tell any monitors apart; that never
/// depends on the filters, so the menu keeps its shape.
fn facets(
    filters: &ListQuery,
    words: &[String],
    rows: &[Row],
    groups: &[(u64, String)],
    tags: &[uptimefish_storage::Tag],
    agents: &[(u64, String)],
) -> Vec<Facet> {
    let count = |of: &dyn Fn(&Row) -> bool| rows.iter().filter(|row| of(row)).count();
    // Tags narrow each other, so theirs count beside every filter.
    let left = |but: &str, of: &dyn Fn(&Row) -> bool| {
        count(&|row| of(row) && matches(row, filters, words, but))
    };
    let counts = Counts::of(
        rows.iter()
            .filter(|row| matches(row, filters, words, "status")),
    );
    let mut out = vec![Facet::new("status", "Status")];
    for (key, label, n) in counts.chips() {
        if let Some(key) = key {
            out[0].add(key, label, n, filters.statuses.contains(&key));
        }
    }
    let mut kinds = Facet::new("type", "Type");
    for (key, label) in KINDS {
        let n = count(&|row| row.kind_key == key);
        let checked = filters.kinds.contains(&key);
        if n > 0 || checked {
            let n = left("type", &|row| row.kind_key == key);
            kinds.add(key, label, n, checked);
        }
    }
    let mut group = Facet::new("group", "Group");
    for (id, name) in groups {
        let key = id.to_string();
        let n = count(&|row| row.group == Some(*id));
        let checked = filters.groups.contains(&key);
        if n > 0 || checked {
            let n = left("group", &|row| row.group == Some(*id));
            group.add(&key, name, n, checked);
        }
    }
    let loose = count(&|row| row.group.is_none());
    let checked = filters.groups.iter().any(|key| key == "none");
    if (loose > 0 && !group.choices.is_empty()) || checked {
        let n = left("group", &|row| row.group.is_none());
        group.add("none", "No group", n, checked);
    }
    let mut tag = Facet::new("tag", "Tags, all of");
    for t in tags {
        let has = |name: &String| name.eq_ignore_ascii_case(&t.name);
        let n = count(&|row| row.tags.iter().any(has));
        let checked = filters.tags.iter().any(has);
        if n > 0 || checked {
            let n = left("", &|row| row.tags.iter().any(has));
            tag.add(&t.name, &t.name, n, checked);
        }
    }
    let mut from = Facet::new("from", "Runs from");
    if !agents.is_empty() {
        let checked = filters.from.iter().any(|key| key == "server");
        from.add(
            "server",
            "This server",
            left("from", &|row| row.location.is_none()),
            checked,
        );
    }
    for (id, name) in agents {
        let key = id.to_string();
        let checked = filters.from.contains(&key);
        let n = left("from", &|row| row.location == Some(*id));
        from.add(&key, name, n, checked);
    }
    let mut alerts = Facet::new("alerts", "Alerts");
    let quiet = count(&|row| !row.alerts);
    if (quiet > 0 && quiet < rows.len()) || filters.silent {
        let n = left("alerts", &|row| !row.alerts);
        alerts.add("none", "Nobody is alerted", n, filters.silent);
    }
    if kinds.choices.len() > 1 || !filters.kinds.is_empty() {
        out.push(kinds);
    }
    out.extend(
        [group, tag, from, alerts]
            .into_iter()
            .filter(|facet| !facet.choices.is_empty()),
    );
    out
}

fn row(
    record: &MonitorRecord,
    monitor_state: Option<&MonitorState>,
    status: StatusView,
    summary: Option<MonitorSummary>,
    pings: bool,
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
    let last = if monitor.check.is_active() {
        recent.last().map(|check| LastCheck {
            at: When::of(now, check.at),
            words: match check.status {
                CheckStatus::Down => "failed".to_owned(),
                // Whether it was up is not kept for these.
                CheckStatus::Maintenance => "during maintenance".to_owned(),
                CheckStatus::Up => format!("up in {}", format::millis(check.latency)),
            },
        })
    } else {
        record.last_ping_at.map(|at| LastCheck {
            at: When::of(now, at),
            words: String::new(),
        })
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
        brief: brief(&target).to_owned(),
        target,
        name: monitor.name.clone(),
        status,
        kind: kind_label(&monitor.check),
        kind_key: kind_key(&monitor.check),
        link: web_address(&monitor.check),
        open: false,
        cause: None,
        unwatched: false,
        paused: monitor.paused,
        checkable: checks::can_check(record),
        every: format::duration(monitor.interval.duration()),
        last,
        pings,
        location: record.location.map(|agent| agent.get()),
        alerts,
        tags: Vec::new(),
        strip: strip::strip(&recent),
        day: Pct::of(day),
        month: Pct::of(month),
        avg: avg
            .filter(|_| monitor.check.is_active())
            .map(format::ms_number),
        changed: changed_at.map(|at| When::of(now, at)),
        day_ratio: day.ratio(),
        month_ratio: month.ratio(),
        latency: avg.filter(|_| monitor.check.is_active()),
        changed_at,
        day_uptime: day,
        group: record.group.map(|group| group.get()),
    }
}

/// The address of the page a monitor checks, for a link that opens it.
pub(crate) fn web_address(check: &Check) -> Option<String> {
    match check {
        Check::Http(http) | Check::Keyword { http, .. } | Check::Json { http, .. } => {
            matches!(http.url.scheme(), "http" | "https").then(|| http.url.to_string())
        }
        _ => None,
    }
}

/// An address as people say it: no `https://`, and no slash after a bare
/// host.
pub(super) fn brief(target: &str) -> &str {
    let rest = target
        .strip_prefix("https://")
        .or_else(|| target.strip_prefix("http://"))
        .unwrap_or(target);
    match rest.strip_suffix('/') {
        Some(host) if !host.contains('/') => host,
        _ => rest,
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

/// Sorts by a figure: monitors without one come last either way round.
fn by_figure<T: PartialOrd>(rows: &mut [Row], reversed: bool, figure: impl Fn(&Row) -> Option<T>) {
    use std::cmp::Ordering;
    rows.sort_by(|a, b| match (figure(a), figure(b)) {
        (Some(a), Some(b)) => {
            let order = a.partial_cmp(&b).unwrap_or(Ordering::Equal);
            if reversed { order.reverse() } else { order }
        }
        (a, b) => b.is_some().cmp(&a.is_some()),
    });
}

fn sort(rows: &mut [Row], sort: Sort, reversed: bool) {
    rows.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then(a.id.cmp(&b.id))
    });
    // The sorts below are stable, so names settle ties. Each `figure` runs
    // smallest first, unless its natural order is the largest first.
    let descending = sort.descending() != reversed;
    match sort {
        Sort::Status => rows.sort_by_key(|row| status_rank(row.status.class)),
        Sort::Name if reversed => rows.reverse(),
        Sort::Name => {}
        Sort::Uptime => by_figure(rows, descending, |row| row.day_ratio),
        Sort::Month => by_figure(rows, descending, |row| row.month_ratio),
        Sort::Latency => by_figure(rows, descending, |row| row.latency),
        Sort::Changed => by_figure(rows, descending, |row| row.changed_at),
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
    use super::brief;

    #[test]
    fn addresses_are_shortened_for_the_list() {
        assert_eq!(brief("https://docs.acme.test/"), "docs.acme.test");
        assert_eq!(brief("http://acme.test/health/"), "acme.test/health/");
        assert_eq!(brief("db1.acme.test:5432"), "db1.acme.test:5432");
        assert_eq!(brief("MX acme.test"), "MX acme.test");
    }
}
