//! A monitor's page, its create and edit forms, and pause, resume, delete,
//! ping-token and channel actions.

use std::collections::BTreeSet;
use std::time::Duration;

use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use uptimefish_api::actions::{self, PingSecret};
use uptimefish_core::schedule::first_due;
use uptimefish_core::{
    Check, CheckResult, JsonExpect, LocationId, MonitorId, MonitorState, Status, Timestamp,
};
use uptimefish_storage::{
    AccountId, Bucket, Channel, ChannelId, IncidentFilter, IncidentRecord, MaintenanceFilter,
    MaintenanceWindow, MonitorRecord, Page, TagId, TimeRange, Uptime,
};

use super::dashboard::{Pct, When};
use super::{Confirm, StatusView, html, html_with, states, status_of};
use crate::auth::{SignedIn, see_other};
use crate::checks;
use crate::error::{WebError, headline, sentence};
use crate::format::{self, ShortStamp, Stamp};
use crate::forms::FieldErrors;
use crate::forms::channel::kind_label as channel_kind_label;
use crate::forms::labels::{self, Labels};
use crate::forms::monitor::{MonitorForm, endpoint, kind_label, target, with_scheme};
use crate::layout::Layout;
use crate::notice::{self, Notice};
use crate::state::WebState;
use crate::strip::{self, CheckKind, Strip, StripCheck};

/// How many results a monitor's page lists: the first few, and a step more
/// each time someone asks for more.
const RESULT_STEPS: [usize; 4] = [15, 50, 100, 200];
/// How far back the list of failed checks goes: raw results are kept for 30
/// days unless the server's settings say otherwise.
const FAILURES_SPAN: ChartRange = RANGES[2];
/// How long the first check may take to start and to be stored, beyond its
/// timeout.
const FIRST_CHECK: Duration = Duration::from_secs(5);
/// Incidents shown on a monitor's page. The incidents page lists them all.
const RECENT_INCIDENTS: u32 = 5;
/// What an uptime says while nothing is known.
const NO_FIGURE: &str = "–";
/// Most outages counted for the downtime figures. A period with more says
/// how many checks failed instead.
const MAX_OUTAGES: u32 = 1_000;

/// A chart range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChartRange {
    pub key: &'static str,
    pub label: &'static str,
    pub span: Duration,
    /// Bucket width; whole hours from 7 days up, so storage reads rollups.
    pub width: Duration,
}

const HOUR: u64 = 3_600;
const RANGES: [ChartRange; 4] = [
    ChartRange {
        key: "24h",
        label: "24 hours",
        span: Duration::from_secs(24 * HOUR),
        width: Duration::from_secs(300),
    },
    ChartRange {
        key: "7d",
        label: "7 days",
        span: Duration::from_secs(7 * 24 * HOUR),
        width: Duration::from_secs(HOUR),
    },
    ChartRange {
        key: "30d",
        label: "30 days",
        span: Duration::from_secs(30 * 24 * HOUR),
        width: Duration::from_secs(4 * HOUR),
    },
    ChartRange {
        key: "90d",
        label: "90 days",
        span: Duration::from_secs(90 * 24 * HOUR),
        width: Duration::from_secs(12 * HOUR),
    },
];

impl ChartRange {
    fn find(key: Option<&str>) -> Self {
        RANGES
            .into_iter()
            .find(|range| Some(range.key) == key)
            .unwrap_or(RANGES[0])
    }

    /// The range ending now.
    fn ending(self, now: Timestamp) -> TimeRange {
        let to = now.saturating_add(Duration::from_millis(1));
        let span = i64::try_from(self.span.as_millis()).unwrap_or(i64::MAX);
        TimeRange::new(
            Timestamp::from_unix_millis(to.as_unix_millis().saturating_sub(span)),
            to,
        )
    }
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RangeQuery {
    range: Option<String>,
    /// `failed` for the failed checks alone.
    results: Option<String>,
    /// How many results to list.
    show: Option<String>,
    /// `failed` after a save whose group, tags or channels could not be
    /// applied.
    labels: Option<String>,
}

/// What a monitor's page shows, all of it in the page's address, so each
/// link changes one part and keeps the others, and so does the refresh.
#[derive(Debug, Clone, Copy)]
struct View {
    id: u64,
    range: ChartRange,
    /// Only the failed checks.
    failed: bool,
    /// How many results, one of [`RESULT_STEPS`].
    show: usize,
}

impl View {
    fn of(id: MonitorId, query: &RangeQuery) -> Self {
        let asked = query.show.as_deref().and_then(|n| n.parse().ok());
        Self {
            id: id.get(),
            range: ChartRange::find(query.range.as_deref()),
            failed: query.results.as_deref() == Some("failed"),
            show: RESULT_STEPS
                .into_iter()
                .find(|step| *step >= asked.unwrap_or(0))
                .unwrap_or(RESULT_STEPS[RESULT_STEPS.len() - 1]),
        }
    }

    /// The address of this view of the page, or with `/live` of its refresh.
    fn href(self, path: &str) -> String {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        if self.range != RANGES[0] {
            query.append_pair("range", self.range.key);
        }
        if self.failed {
            query.append_pair("results", "failed");
        }
        if self.show != RESULT_STEPS[0] {
            query.append_pair("show", &self.show.to_string());
        }
        let query = query.finish();
        let mark = if query.is_empty() { "" } else { "?" };
        format!("/monitors/{}{path}{mark}{query}", self.id)
    }

    /// The same view with one step more results, unless this is the last.
    fn more(self) -> Option<Self> {
        let show = RESULT_STEPS.into_iter().find(|step| *step > self.show)?;
        Some(Self { show, ..self })
    }
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct TypeQuery {
    #[serde(rename = "type")]
    kind: Option<String>,
    /// Set while editing a monitor that has a ping URL.
    ping: Option<String>,
}

/// `GET /monitors/new`'s query: the check type and starting values for a
/// few fields, as quick search and the private networks page link with for an
/// address, or the monitor to copy.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct NewQuery {
    #[serde(rename = "type")]
    kind: Option<String>,
    name: Option<String>,
    url: Option<String>,
    host: Option<String>,
    port: Option<String>,
    /// The id of one of the account's monitors, whose settings fill the
    /// form.
    copy: Option<String>,
}

/// The longest starting value taken from a link; a longer one is ignored
/// rather than cut.
const MAX_STARTING_VALUE: usize = 2048;

impl NewQuery {
    /// A blank form of the asked-for type, with the starting values filled
    /// in. They are only starting values: saving checks them like any other.
    fn form(&self) -> MonitorForm {
        let mut form = MonitorForm::new(self.kind.as_deref().unwrap_or("http"));
        let start = |value: &Option<String>| {
            value
                .as_deref()
                .map(str::trim)
                .filter(|value| value.len() <= MAX_STARTING_VALUE)
                .unwrap_or_default()
                .to_owned()
        };
        form.name = start(&self.name);
        form.url = with_scheme(&start(&self.url)).into_owned();
        form.host = start(&self.host);
        let port = start(&self.port);
        if !port.is_empty() {
            form.port = port;
        }
        form
    }

    /// Whether the form starts with values of its own, rather than the
    /// type's.
    fn is_filled(&self) -> bool {
        [&self.name, &self.url, &self.host, &self.port, &self.copy]
            .into_iter()
            .flatten()
            .any(|value| !value.trim().is_empty())
    }
}

/// The monitor a new one is a copy of, as the form mentions it.
#[derive(Clone)]
struct Copied {
    id: u64,
    name: String,
}

impl Copied {
    fn of(record: &MonitorRecord) -> Self {
        Self {
            id: record.monitor.id.get(),
            name: record.monitor.name.clone(),
        }
    }
}

/// A name for a copy that no other monitor has: "Copy of Orders", then
/// "Copy of Orders 2". A copy of a copy is not called a copy twice.
fn copy_name(name: &str, taken: &BTreeSet<&str>) -> String {
    let first = format!("Copy of {}", name.strip_prefix("Copy of ").unwrap_or(name));
    if !taken.contains(first.as_str()) {
        return first;
    }
    (2..)
        .map(|n| format!("{first} {n}"))
        .find(|name| !taken.contains(name.as_str()))
        .unwrap_or(first)
}

/// A link to a chart range.
struct RangeLink {
    key: &'static str,
    href: String,
    /// Its response times, for chart.js to change the range in place.
    series: String,
    label: &'static str,
    current: bool,
}

/// A link to other results: all, or the failed ones.
struct ViewLink {
    key: &'static str,
    href: String,
    label: &'static str,
    current: bool,
}

/// A labelled figure.
pub(crate) struct Figure {
    pub label: &'static str,
    pub value: String,
    /// Written by a person or a machine, so shown as it is spelled.
    pub code: bool,
}

impl Figure {
    fn new(label: &'static str, value: impl Into<String>) -> Self {
        Self {
            label,
            value: value.into(),
            code: false,
        }
    }

    fn code(label: &'static str, value: impl Into<String>) -> Self {
        Self {
            code: true,
            ..Self::new(label, value)
        }
    }
}

/// An uptime figure.
struct UptimeFigure {
    label: &'static str,
    value: String,
    /// `""`, `low` or `bad`, as in the Monitors list.
    class: &'static str,
    /// How long it was down: `22m down`.
    down: Option<String>,
    /// The checks behind it, in words.
    note: String,
}

/// How long the monitor's checks took over the chart's range.
struct ResponseTimes {
    average: String,
    slowest: String,
}

/// A certificate's days left.
struct Certificate {
    days: u32,
    /// With this many days left, the check fails.
    least: u32,
    /// `""`, `low` within a week of failing and `bad` once it does.
    class: &'static str,
}

/// One check result.
struct CheckRow {
    at: ShortStamp,
    up: bool,
    outcome: String,
    elapsed: String,
    tls_days: Option<u32>,
    /// Run in a maintenance window, so it did not count.
    maintenance: bool,
}

/// One of the monitor's latest incidents.
struct Outage {
    id: u64,
    cause: String,
    open: bool,
    started: ShortStamp,
    duration: String,
}

/// When the monitor was last heard from, and when it will be again as far
/// as this server knows: `Checked <just now>, next <in 40 seconds>`.
struct Timing {
    /// `Checked`, `Last ping` and so on, before `last`, or alone.
    words: String,
    last: Option<When>,
    /// ` by agent Office`.
    by: String,
    next: Option<NextTime>,
}

/// The end of a [`Timing`].
struct NextTime {
    words: &'static str,
    at: When,
    /// Still to come, so `at` is counted down.
    ahead: bool,
}

/// The outage the monitor is in.
struct Down {
    since: Option<Timestamp>,
    /// The incident's id and why it failed. A moment may pass between the
    /// status and its incident.
    incident: Option<(u64, String)>,
}

/// A [`Down`], as the page's head says it.
struct DownView {
    since: Option<ShortStamp>,
    /// The incident's id and why it failed.
    incident: Option<(u64, String)>,
}

/// A label on the monitor, linked to the others in the list that have it.
struct Label {
    name: String,
    href: String,
}

/// A heartbeat monitor's ping URL: the full URL right after it was issued,
/// otherwise with the token hidden, since only its hash is stored.
pub(crate) struct PingView {
    pub url: String,
    pub fresh: bool,
    pub has_token: bool,
}

impl PingView {
    /// Whether there is something to do with it: copy it, or create one.
    fn is_wanted(&self) -> bool {
        self.fresh || !self.has_token
    }

    /// A command that calls it, for the end of a cron job. Quiet, or cron
    /// would mail its output each time.
    fn command(&self) -> String {
        format!("curl -fsS -m 10 --retry 3 -o /dev/null {}", self.url)
    }
}

/// A channel that may alert for the monitor.
#[derive(Clone)]
pub(crate) struct ChannelLink {
    pub id: u64,
    pub name: String,
    pub kind: &'static str,
    pub linked: bool,
    pub enabled: bool,
}

#[derive(Template)]
#[template(path = "monitor.html")]
struct MonitorPage {
    layout: Layout,
    id: u64,
    name: String,
    kind: &'static str,
    /// What it checks; `None` for a heartbeat, which its job calls.
    target: Option<String>,
    /// The target to copy, without the words around it.
    address: Option<String>,
    /// The target as a link, for one a browser can open.
    target_url: Option<String>,
    status: StatusView,
    since: Option<When>,
    /// The outage it is in, also during maintenance.
    down: Option<DownView>,
    /// Why the newest check failed, while that alone does not make it down.
    failing: Option<String>,
    /// How many failed checks in a row make it down.
    threshold: u32,
    timing: Timing,
    paused: bool,
    /// Whether it is checked, rather than pinged.
    active: bool,
    /// Whether "Check now" works for it, see [`checks::can_check`].
    checkable: bool,
    /// Where the page asks for its own refresh.
    live: String,
    /// When it does.
    refresh: String,
    strip: Strip,
    /// Whether the strip tells the whole story. A heartbeat's pings are not
    /// stored one by one, only the misses.
    strip_shown: bool,
    /// When the strip's oldest and newest checks ran.
    strip_span: Option<(When, When)>,
    response: Option<ResponseTimes>,
    ranges: Vec<RangeLink>,
    range: ChartRange,
    series_url: String,
    uptimes: Vec<UptimeFigure>,
    settings: Vec<Figure>,
    checks: Vec<CheckRow>,
    /// Which results: all, or the failed ones.
    filters: Vec<ViewLink>,
    failed: bool,
    /// More results than listed, and the view with more of them, unless this
    /// is the most the page lists.
    more: Option<Option<String>>,
    outages: Vec<Outage>,
    certificate: Option<Certificate>,
    ping: Option<PingView>,
    channels: Vec<ChannelLink>,
    group: Option<Label>,
    tags: Vec<Label>,
    /// The maintenance window it is in, or the next one planned.
    maintenance: Option<MaintenanceNote>,
    /// The last save could not apply the requested group, tags or channels.
    labels_failed: bool,
    /// Said in place of the results until there are any.
    first_check: String,
}

impl MonitorPage {
    /// Whether no enabled channel alerts for it, so an outage goes unseen.
    fn alerts_nobody(&self) -> bool {
        !self.paused && !self.someone()
    }

    fn someone(&self) -> bool {
        self.channels.iter().any(|c| c.linked && c.enabled)
    }

    /// Whether there is a figure to show: not before the first check.
    fn has_figures(&self) -> bool {
        self.response.is_some()
            || self.certificate.is_some()
            || self.uptimes.iter().any(|figure| figure.value != NO_FIGURE)
    }

    /// The strip's kinds of bar other than a healthy one, as its key lists
    /// them.
    fn strip_kinds(&self) -> Vec<(&'static str, &'static str)> {
        [
            ("s-slow", "Slow"),
            ("s-down", "Failed"),
            ("s-maint", "In maintenance"),
        ]
        .into_iter()
        .filter(|(class, _)| self.strip.marks.iter().any(|mark| mark.class == *class))
        .collect()
    }

    /// Channels ticked to alert for it, for people who cannot change them.
    fn linked(&self) -> Vec<&ChannelLink> {
        self.channels.iter().filter(|c| c.linked).collect()
    }
}

/// A newly issued ping URL on its own, for when the monitor's page cannot
/// be loaded right after issuing it. The URL is shown only once, so it must
/// reach the person even then.
#[derive(Template)]
#[template(path = "ping_issued.html")]
struct PingIssued {
    layout: Layout,
    id: u64,
    url: String,
    labels_failed: bool,
}

/// A maintenance window, as the monitor's page mentions it.
struct MaintenanceNote {
    id: u64,
    title: String,
    /// In the window now, since then; otherwise it is planned.
    active: bool,
    starts: Timestamp,
    /// When it ends if active, otherwise when it starts.
    at: Stamp,
}

#[derive(Template)]
#[template(path = "monitor_form.html")]
struct FormPage {
    layout: Layout,
    form: MonitorForm,
    errors: FieldErrors,
    action: String,
    cancel: String,
    /// The monitor being edited, by its saved name; `None` for a new one.
    editing: Option<String>,
    /// The form starts with values of its own, which another type of check
    /// takes over where it has the same fields.
    filled: bool,
    /// The monitor it starts as a copy of.
    copied: Option<Copied>,
    /// Existing group and tag names, suggested by the fields.
    groups: Vec<String>,
    tag_names: Vec<String>,
    /// The account's agents, by id and name, for "Runs from"; `None`
    /// hides the choice while agents are disabled.
    agents: Option<Vec<(u64, String)>>,
    /// Channels to choose for a new monitor. An existing one's are on its
    /// page, so `None` while editing.
    channels: Option<Vec<ChannelLink>>,
}

impl FormPage {
    /// Whether only its address and name were given, by a link: the other
    /// values are still the type's own.
    fn is_started(&self) -> bool {
        self.editing.is_none() && self.copied.is_none() && self.errors.is_empty()
    }

    /// Whether "Runs from" has `value` chosen: `server` by default.
    fn runs_from_is(&self, value: &str) -> bool {
        self.form.runs_from.as_deref().unwrap_or("server") == value
    }
}

/// The account's channels for a new monitor's form, ticked where `linked`.
pub(crate) async fn channel_choices(
    state: &WebState,
    user: &SignedIn,
    linked: impl Fn(&Channel) -> bool,
) -> Result<Vec<ChannelLink>, WebError> {
    Ok(state
        .api()
        .storage()
        .channels(user.account())
        .await?
        .into_iter()
        .map(|channel| ChannelLink {
            id: channel.id.get(),
            linked: linked(&channel),
            kind: channel_kind_label(&channel.kind),
            name: channel.name,
            enabled: channel.enabled,
        })
        .collect())
}

/// The choices for "Runs from": `None` while agents are disabled.
async fn agent_choices(
    state: &WebState,
    user: &SignedIn,
) -> Result<Option<Vec<(u64, String)>>, WebError> {
    if !crate::layout::agents_enabled() {
        return Ok(None);
    }
    let agents = state.api().storage().agents(user.account()).await?;
    Ok(Some(
        agents
            .into_iter()
            .map(|agent| (agent.id.get(), agent.name))
            .collect(),
    ))
}

/// Where the form says the monitor runs from: `None` when it does not say,
/// `Some(None)` for this server and `Some(Some(agent))` for an agent.
fn runs_from(form: &MonitorForm) -> Result<Option<Option<LocationId>>, FieldErrors> {
    match form.runs_from.as_deref().map(str::trim) {
        None => Ok(None),
        Some("" | "server") => Ok(Some(None)),
        Some(id) => id
            .parse()
            .map(|id| Some(Some(LocationId(id))))
            .map_err(|_| {
                let mut errors = FieldErrors::default();
                errors.add("runs_from", "Choose this server or one of your agents.");
                errors
            }),
    }
}

/// The parts of the form that depend on the type, swapped in when it
/// changes.
#[derive(Template)]
#[template(path = "monitor_kind_fields.html")]
struct CheckFields {
    form: MonitorForm,
    errors: FieldErrors,
}

/// A path id; anything else is 404, like a missing monitor.
pub(crate) fn path_id(raw: &str) -> Result<u64, WebError> {
    raw.parse().map_err(|_| WebError::not_found())
}

/// `GET /monitors/{id}`.
pub(crate) async fn show(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
    Query(query): Query<RangeQuery>,
) -> Result<Response, WebError> {
    let id = MonitorId(path_id(&id)?);
    let record = state.api().storage().monitor(user.account(), id).await?;
    let mut page = monitor_page(&state, &user, &record, &query, None).await?;
    page.labels_failed = query.labels.as_deref() == Some("failed");
    html(&page)
}

/// `GET /monitors/{id}/live`: the same page, for its own refresh. Once the
/// monitor is gone the browser loads the page again, which says so.
pub(crate) async fn live(
    state: State<WebState>,
    user: SignedIn,
    id: Path<String>,
    query: Query<RangeQuery>,
) -> Result<Response, WebError> {
    match show(state, user, id, query).await {
        Err(WebError::Api(error)) if error.status() == StatusCode::NOT_FOUND => {
            Ok((StatusCode::NOT_FOUND, [("hx-refresh", "true")]).into_response())
        }
        shown => shown,
    }
}

async fn monitor_page(
    state: &WebState,
    user: &SignedIn,
    record: &MonitorRecord,
    query: &RangeQuery,
    fresh_ping: Option<&PingSecret>,
) -> Result<MonitorPage, WebError> {
    let api = state.api();
    let storage = api.storage();
    let account = user.account();
    let monitor = &record.monitor;
    let id = monitor.id;
    let active = monitor.check.is_active();
    let now = api.now();
    let view = View::of(id, query);
    let states = states(storage.as_ref(), account).await?;
    let monitor_state = states.get(&id);

    // Enough for the strip, and one more than listed says whether there are
    // more.
    let wanted = strip::STRIP_CHECKS.max(view.show + 1);
    let recent = storage
        .results(
            account,
            id,
            RANGES[3].ending(now),
            Page::first(u32::try_from(wanted).unwrap_or(u32::MAX)),
        )
        .await?;
    let newest = recent.first();
    // A ping is not stored as a result, only a missed one is.
    let misses_only = !active && !recent.iter().any(|result| result.outcome.is_up());

    let windows: Vec<MaintenanceWindow> = storage
        .maintenance_windows(account, MaintenanceFilter::All, Page::first(200))
        .await?
        .into_iter()
        .filter(|window| window.monitors.contains(&id))
        .collect();
    let in_window = |at: Timestamp| windows.iter().any(|window| window.is_active(at));
    let maintenance = maintenance_note(&windows, now);
    let in_maintenance = maintenance.as_ref().is_some_and(|note| note.active);

    let strip_checks: Vec<StripCheck> = recent
        .iter()
        .take(strip::STRIP_CHECKS)
        .rev()
        .map(|result| StripCheck {
            at: result.started_at,
            kind: if in_window(result.started_at) {
                CheckKind::Maintenance
            } else if result.outcome.is_up() {
                CheckKind::Up
            } else {
                CheckKind::Down
            },
            latency: result.elapsed,
            detail: result
                .outcome
                .failure()
                .map(|failure| sentence(&failure.to_string())),
        })
        .collect();
    let strip_span = strip_checks
        .first()
        .zip(strip_checks.last())
        .map(|(first, last)| (When::of(now, first.at), When::of(now, last.at)));
    let certificate = match &monitor.check {
        Check::Tls(tls) => recent
            .iter()
            .find_map(|result| result.tls_days_remaining)
            .map(|days| Certificate::of(days, tls.min_days_remaining)),
        _ => None,
    };

    // Every outage in the longest range, for the downtime figures.
    let outages = storage
        .filtered_incidents(
            account,
            &IncidentFilter {
                monitor: Some(id),
                since: Some(RANGES[3].ending(now).from),
                ..IncidentFilter::default()
            },
            Page::first(MAX_OUTAGES),
        )
        .await?;
    let mut uptimes = Vec::with_capacity(RANGES.len());
    for range in RANGES {
        let period = range.ending(now);
        let checked = storage.uptime(account, id, period).await?;
        let watched = watched(record, monitor_state, period);
        let down = (outages.len() < MAX_OUTAGES as usize)
            .then(|| watched.map_or(Duration::ZERO, |watched| downtime(&outages, watched)));
        // Misses alone say nothing about the pings that came, so a heartbeat
        // counts time instead of checks.
        let uptime = match down {
            Some(down) if misses_only => watched.map_or_else(Uptime::default, |watched| {
                time_up(record, watched, down, !outages.is_empty())
            }),
            _ => checked,
        };
        uptimes.push(UptimeFigure {
            label: range.key,
            value: format::uptime(uptime),
            class: Pct::of(uptime).class,
            down: down
                .filter(|down| !down.is_zero())
                .map(|down| format!("{} down", format::duration(down))),
            note: if active {
                checks_note(checked)
            } else {
                missed_note(checked)
            },
        });
    }

    let response = if active {
        let buckets = storage
            .series(account, id, view.range.ending(now), view.range.width)
            .await?;
        response_times(&buckets)
    } else {
        None
    };

    let mut listed = if view.failed {
        storage
            .failed_results(
                account,
                id,
                FAILURES_SPAN.ending(now),
                Page::first(u32::try_from(view.show + 1).unwrap_or(u32::MAX)),
            )
            .await?
    } else {
        recent.clone()
    };
    let more = (listed.len() > view.show).then(|| view.more().map(|more| more.href("")));
    listed.truncate(view.show);
    let checks = listed
        .iter()
        .map(|result| CheckRow {
            at: ShortStamp {
                now,
                at: result.started_at,
            },
            up: result.outcome.is_up(),
            outcome: match (&result.outcome, result.outcome.failure()) {
                (_, Some(failure)) => headline(&failure.to_string()),
                (uptimefish_core::Outcome::Up { status: Some(code) }, None) => {
                    format!("Up (HTTP {code})")
                }
                _ => "Up".to_owned(),
            },
            elapsed: took(result.elapsed),
            tls_days: result.tls_days_remaining,
            maintenance: in_window(result.started_at),
        })
        .collect();

    let latest = storage
        .monitor_incidents(account, id, Page::first(RECENT_INCIDENTS))
        .await?;
    let status = status_of(record, monitor_state);
    let down = (status == Status::Down).then(|| Down::of(&latest, monitor_state));
    let failing = newest
        .filter(|result| {
            matches!(status, Status::Up | Status::Pending)
                && active
                && monitor.failure_threshold.get() > 1
                && !in_window(result.started_at)
        })
        .and_then(|result| result.outcome.failure())
        .map(|failure| headline(&failure.to_string()));

    let ping = match monitor.check {
        Check::Heartbeat(_) => Some(PingView {
            url: match fresh_ping {
                Some(secret) => secret.ping_url().to_owned(),
                None => format!(
                    "{}/ping/••••••••",
                    api.config().base_url.as_str().trim_end_matches('/')
                ),
            },
            fresh: fresh_ping.is_some(),
            has_token: record.has_ping_token || fresh_ping.is_some(),
        }),
        _ => None,
    };

    let linked: BTreeSet<ChannelId> = storage
        .monitor_channels(account, id)
        .await?
        .into_iter()
        .map(|channel| channel.id)
        .collect();
    let channels = channel_choices(state, user, |channel| linked.contains(&channel.id)).await?;

    let agent = match record.location {
        Some(agent) => storage
            .agent(account, agent)
            .await
            .ok()
            .map(|agent| agent.name),
        None => None,
    };
    let changed = monitor_state
        .filter(|state| state.status == status)
        .and_then(|state| state.since);
    // In maintenance the state's age is not the maintenance's.
    let since = match (&maintenance, &down) {
        (Some(note), _) if note.active && !monitor.paused => Some(note.starts),
        (_, Some(down)) => down.since,
        _ => changed,
    };
    let timing = Timing::of(record, monitor_state, newest, agent.as_deref(), now);
    let (group, tags) = labels_of(state, account, record).await?;
    let paused = monitor.paused;
    Ok(MonitorPage {
        layout: Layout::signed_in(monitor.name.clone(), "monitors", user),
        id: id.get(),
        name: monitor.name.clone(),
        kind: kind_label(&monitor.check),
        target: active.then(|| target(&monitor.check)),
        address: match &monitor.check {
            Check::Heartbeat(_) => None,
            Check::Dns(dns) => Some(dns.name.clone()),
            check => Some(target(check)),
        },
        target_url: monitor.check.http().map(|http| http.url.to_string()),
        status: if in_maintenance && !paused {
            StatusView::MAINTENANCE
        } else {
            StatusView::of(status)
        },
        since: since.map(|at| When::of(now, at)),
        down: down.map(|down| DownView {
            since: down.since.map(|at| ShortStamp { now, at }),
            incident: down.incident,
        }),
        failing,
        threshold: monitor.failure_threshold.get(),
        paused,
        active,
        checkable: checks::can_check(record),
        live: view.href("/live"),
        refresh: refresh(status, &timing, now),
        timing: timing.line,
        strip: strip::strip(&strip_checks),
        strip_shown: !misses_only,
        strip_span,
        response,
        ranges: RANGES
            .into_iter()
            .map(|range| RangeLink {
                key: range.key,
                href: View { range, ..view }.href(""),
                series: format!("/monitors/{}/series.json?range={}", id.get(), range.key),
                label: range.label,
                current: range == view.range,
            })
            .collect(),
        range: view.range,
        series_url: format!(
            "/monitors/{}/series.json?range={}",
            id.get(),
            view.range.key
        ),
        uptimes,
        settings: settings(record, agent),
        checks,
        filters: [("all", "All", false), ("failed", "Failures", true)]
            .into_iter()
            .map(|(key, label, failed)| ViewLink {
                key,
                href: View {
                    failed,
                    show: RESULT_STEPS[0],
                    ..view
                }
                .href(""),
                label,
                current: failed == view.failed,
            })
            .collect(),
        failed: view.failed,
        more,
        outages: latest
            .into_iter()
            .map(|record| Outage {
                id: record.id.get(),
                cause: headline(&record.incident.cause.to_string()),
                open: record.incident.is_open(),
                started: ShortStamp {
                    now,
                    at: record.incident.started_at,
                },
                duration: format::duration(record.incident.duration(now)),
            })
            .collect(),
        certificate,
        ping,
        channels,
        group,
        tags,
        maintenance,
        labels_failed: false,
        first_check: if active && paused {
            "Not checked while it is paused.".to_owned()
        } else if active {
            "The first check shows up here by itself.".to_owned()
        } else if paused || record.last_ping_at.is_some() {
            "No missed pings.".to_owned()
        } else {
            "Waiting for the first ping. Only missed ones are listed here.".to_owned()
        },
    })
}

/// When the page asks for its own refresh: on a timer, sooner while there is
/// news to wait for; just after the next check is due; and at once after a
/// button did something (`actions.js`).
fn refresh(status: Status, timing: &Schedule, now: Timestamp) -> String {
    let every = match status {
        Status::Pending => 10,
        Status::Down => 30,
        Status::Up | Status::Paused => 60,
    };
    let mut triggers = format!("every {every}s, uf-refresh from:body");
    if timing.soon {
        triggers.push_str(", load delay:2s");
    } else if let Some(next) = timing.next_check {
        // A few seconds for the check to run.
        let wait = next.duration_since(now).unwrap_or_default().as_secs() + 5;
        if wait < every {
            triggers.push_str(&format!(", load delay:{wait}s"));
        }
    }
    triggers
}

/// A [`Timing`], and the time of the next check when this server knows it.
struct Schedule {
    line: Timing,
    next_check: Option<Timestamp>,
    /// A result is on its way.
    soon: bool,
}

impl Timing {
    /// Says only what is known. The next check has a time while this server
    /// runs the monitor and has kept to its schedule: an agent asks for its
    /// work when it can, and a stopped engine checks nothing.
    fn of(
        record: &MonitorRecord,
        state: Option<&MonitorState>,
        newest: Option<&CheckResult>,
        agent: Option<&str>,
        now: Timestamp,
    ) -> Schedule {
        let monitor = &record.monitor;
        let interval = monitor.interval.duration();
        let next = |words, at: Timestamp, ahead: bool| {
            let mut when = When::of(now, at);
            if ahead {
                when.words = format::soon_words(now, at);
            }
            NextTime {
                words,
                at: when,
                ahead,
            }
        };
        let line = |words: &str, last: Option<Timestamp>, next: Option<NextTime>| Timing {
            words: words.to_owned(),
            last: last.map(|at| When::of(now, at)),
            by: String::new(),
            next,
        };
        let unscheduled = |line| Schedule {
            line,
            next_check: None,
            soon: false,
        };
        if let Check::Heartbeat(heartbeat) = &monitor.check {
            // Resumed after a pause, it waits for a ping from then on, as the
            // engine does, not since the one before the pause.
            let resumed = state.and_then(|state| match state.status {
                Status::Pending => state.since,
                Status::Paused => Some(record.updated_at),
                Status::Up | Status::Down => None,
            });
            let from = record.last_ping_at.max(resumed);
            let due = from.unwrap_or(record.created_at).saturating_add(interval);
            // A late ping still counts until the grace period is over.
            let in_time = now < heartbeat.overdue_at(monitor.interval, record.created_at, from);
            // The engine counts from a resume, and may have put the state from
            // before the pause back. While it calls the job up, a ping that
            // looks late here is not: when it is due is then not known.
            let fine = state.is_some_and(|s| s.status == Status::Up && s.consecutive_failures == 0);
            let next = match (record.last_ping_at, in_time) {
                _ if monitor.paused => None,
                (Some(_), true) => Some(next("next expected", due, true)),
                (Some(_), false) if fine => None,
                (Some(_), false) => Some(next("next was due", due, false)),
                (None, true) => Some(next("first expected", due, true)),
                (None, false) => Some(next("first was due", due, false)),
            };
            let words = match record.last_ping_at {
                Some(_) => "Last ping",
                None => "No ping yet",
            };
            return unscheduled(line(words, record.last_ping_at, next));
        }
        // The state is stored just before the result that made it.
        let fresh = |at: &Timestamp| now < at.saturating_add(interval + monitor.timeout);
        let last = newest.map(|result| result.started_at).or_else(|| {
            state
                .filter(|state| matches!(state.status, Status::Up | Status::Down))
                .and_then(|state| state.since)
                .filter(fresh)
        });
        if monitor.paused {
            return unscheduled(match last {
                Some(_) => line("Last checked", last, None),
                // Nor is it known whether it ever was: old results are not
                // kept.
                None => line("Not checked while it is paused", None, None),
            });
        }
        if record.location.is_some() {
            let mut line = match last {
                Some(_) => line("Checked", last, None),
                None => line("Waiting for a check", None, None),
            };
            line.by = agent.map_or_else(
                || " by an agent".to_owned(),
                |name| format!(" by agent {name}"),
            );
            return unscheduled(line);
        }
        // Two slots without a result, or a sign of one, and nobody is
        // checking.
        let patience = interval * 2 + monitor.timeout;
        let heard = last
            .unwrap_or(record.created_at)
            .max(record.updated_at)
            .max(record.created_at);
        let next_check = (heard.saturating_add(patience) > now)
            .then(|| first_due(monitor.id, monitor.interval, now));
        // One added here is checked at once, see `check_saved`. One added
        // through the API waits for its slot; that is not known here.
        let just_added = last.is_none()
            && now
                < record
                    .created_at
                    .saturating_add(monitor.timeout + FIRST_CHECK);
        let words = match (last, next_check) {
            (Some(_), _) => "Checked",
            (None, Some(_)) => "Not checked yet",
            (None, None) => "Waiting for a check",
        };
        let next_words = if last.is_some() {
            "next"
        } else {
            "first check"
        };
        Schedule {
            line: line(words, last, next_check.map(|at| next(next_words, at, true))),
            next_check,
            // Or a state without its result: that is about to be stored.
            soon: just_added || (newest.is_none() && last.is_some()),
        }
    }
}

impl Down {
    /// The outage of a monitor that is down, from its latest incidents.
    fn of(latest: &[IncidentRecord], state: Option<&MonitorState>) -> Self {
        let open = latest.iter().find(|record| record.incident.is_open());
        Self {
            since: open
                .map(|record| record.incident.started_at)
                .or_else(|| state.and_then(|state| state.since)),
            incident: open.map(|record| {
                (
                    record.id.get(),
                    headline(&record.incident.cause.to_string()),
                )
            }),
        }
    }
}

impl Certificate {
    fn of(days: u32, least: u32) -> Self {
        Self {
            days,
            least,
            class: if days <= least {
                "bad"
            } else if days <= least.saturating_add(7) {
                "low"
            } else {
                ""
            },
        }
    }
}

/// The maintenance window among `windows` that covers `now`, or else the next
/// one planned.
fn maintenance_note(windows: &[MaintenanceWindow], now: Timestamp) -> Option<MaintenanceNote> {
    windows
        .iter()
        .filter(|window| window.is_active(now) || window.is_upcoming(now))
        .min_by_key(|window| (!window.is_active(now), window.starts_at))
        .map(|window| MaintenanceNote {
            id: window.id.get(),
            title: window.title.clone(),
            active: window.is_active(now),
            starts: window.starts_at,
            at: Stamp(if window.is_active(now) {
                window.ends_at
            } else {
                window.starts_at
            }),
        })
}

/// The part of `period` in which someone was watching: a pause ends it, as
/// nobody knows how a paused monitor does. `None` when it was paused all
/// along.
pub(super) fn watched(
    record: &MonitorRecord,
    state: Option<&MonitorState>,
    period: TimeRange,
) -> Option<TimeRange> {
    if !record.monitor.paused {
        return Some(period);
    }
    let paused_at = state
        .filter(|state| state.status == Status::Paused)
        .and_then(|state| state.since)
        .unwrap_or(record.updated_at);
    let to = paused_at.min(period.to);
    (to > period.from).then(|| TimeRange::new(period.from, to))
}

/// How long the outages lasted within `period`.
pub(super) fn downtime(outages: &[IncidentRecord], period: TimeRange) -> Duration {
    outages
        .iter()
        .filter_map(|record| {
            let from = record.incident.started_at.max(period.from);
            let to = record.incident.resolved_at.unwrap_or(period.to);
            to.min(period.to).duration_since(from)
        })
        .sum()
}

/// The part of `period` a monitor was not down in, in milliseconds, since
/// it was made; nothing before its first ping or miss.
pub(super) fn time_up(
    record: &MonitorRecord,
    period: TimeRange,
    down: Duration,
    missed: bool,
) -> Uptime {
    if record.last_ping_at.is_none() && !missed {
        return Uptime { checks: 0, up: 0 };
    }
    let millis = |length: Duration| u64::try_from(length.as_millis()).unwrap_or(u64::MAX);
    let from = record.created_at.max(period.from);
    let checks = millis(period.to.duration_since(from).unwrap_or_default());
    Uptime {
        checks,
        up: checks.saturating_sub(millis(down)),
    }
}

/// The checks behind an uptime figure: a percentage says little about one
/// failure in ten or in ten thousand.
fn checks_note(uptime: Uptime) -> String {
    let failed = uptime.checks.saturating_sub(uptime.up);
    let checks = grouped(uptime.checks);
    match (uptime.checks, failed) {
        (0, _) => "No checks".to_owned(),
        (1, 0) => "1 check, passed".to_owned(),
        (_, 0) => format!("All {checks} checks passed"),
        _ => format!("{} of {checks} failed", grouped(failed)),
    }
}

/// How many pings did not come. The ones that did are not stored one by one.
fn missed_note(uptime: Uptime) -> String {
    match uptime.checks.saturating_sub(uptime.up) {
        0 => String::new(),
        1 => "1 missed ping".to_owned(),
        n => format!("{} missed pings", grouped(n)),
    }
}

/// A count with its thousands apart: `1,440`.
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// The mean and the slowest of the up checks in `buckets`; `None` without
/// any.
fn response_times(buckets: &[Bucket]) -> Option<ResponseTimes> {
    let up: u128 = buckets.iter().map(|b| u128::from(b.uptime.up)).sum();
    let sum: u128 = buckets
        .iter()
        .filter_map(|b| Some(b.latency_avg?.as_millis() * u128::from(b.uptime.up)))
        .sum();
    let slowest = buckets.iter().filter_map(|b| b.latency_max).max()?;
    let average = u64::try_from(sum.checked_div(up)?).unwrap_or(u64::MAX);
    Some(ResponseTimes {
        average: took(Duration::from_millis(average)),
        slowest: took(slowest),
    })
}

/// How long a check took, as the chart writes it: `123 ms`, or `1.25 s` from
/// a second up.
fn took(length: Duration) -> String {
    if length < Duration::from_secs(1) {
        return format::millis(length);
    }
    let seconds = format!("{:.2}", length.as_secs_f64());
    format!("{} s", seconds.trim_end_matches('0').trim_end_matches('.'))
}

/// What the check looks for beyond an answer, for the page's summary of its
/// settings. Request headers may hold secrets, so they are not listed.
fn expectations(check: &Check) -> Vec<Figure> {
    let mut figures = Vec::new();
    match check {
        Check::Keyword { keyword, .. } => figures.push(Figure::code(
            if keyword.present {
                "Must say"
            } else {
                "Must not say"
            },
            &keyword.text,
        )),
        Check::Json { json, .. } => {
            figures.push(match json.pointer.as_str() {
                "" => Figure::new("Looks at", "The whole answer"),
                pointer => Figure::code("Looks at", pointer),
            });
            figures.push(match &json.expect {
                JsonExpect::Exists => Figure::new("It must", "Be there, whatever it says"),
                JsonExpect::Equals(value) => Figure::code("It must be", value.to_string()),
            });
        }
        Check::Dns(dns) if !dns.expected_values.is_empty() => {
            figures.push(Figure::code("Must answer", dns.expected_values.join(", ")));
        }
        Check::Tls(tls) => {
            // The page's address is the name the certificate is for.
            if tls.sni.is_some() {
                figures.push(Figure::code("Connects to", endpoint(&tls.host, tls.port)));
            }
            figures.push(Figure::new(
                "Warns",
                match tls.min_days_remaining {
                    1 => "1 day before it expires".to_owned(),
                    days => format!("{days} days before it expires"),
                },
            ));
        }
        Check::Heartbeat(heartbeat) => figures.push(Figure::new(
            "May be late by",
            format::duration(heartbeat.grace),
        )),
        Check::Http(_) | Check::Tcp(_) | Check::Dns(_) => {}
    }
    if let Some(http) = check.http() {
        let codes: Vec<String> = http
            .accepted_status
            .iter()
            .map(|range| {
                if range.min == range.max {
                    range.min.to_string()
                } else {
                    format!("{}–{}", range.min, range.max)
                }
            })
            .collect();
        figures.push(Figure::new("Up with status", codes.join(", ")));
    }
    figures
}

/// The settings that say how it is checked.
fn settings(record: &MonitorRecord, agent: Option<String>) -> Vec<Figure> {
    let monitor = &record.monitor;
    let active = monitor.check.is_active();
    let mut settings = vec![Figure::new(
        if active {
            "Checked every"
        } else {
            "Runs every"
        },
        format::duration(monitor.interval.duration()),
    )];
    if active {
        settings.push(Figure::new(
            "Gives up after",
            format::duration(monitor.timeout),
        ));
    }
    if let Some(agent) = agent {
        settings.push(Figure::new("Runs from", format!("Agent {agent}")));
    }
    settings.extend(expectations(&monitor.check));
    settings.push(Figure::new(
        "Down after",
        match (active, monitor.failure_threshold.get()) {
            (true, 1) => "1 failed check".to_owned(),
            (true, n) => format!("{n} failed checks in a row"),
            (false, 1) => "1 missed ping".to_owned(),
            (false, n) => format!("{n} missed pings in a row"),
        },
    ));
    settings
}

/// The monitor's group and tags, each with the list of the monitors in it.
async fn labels_of(
    state: &WebState,
    account: AccountId,
    record: &MonitorRecord,
) -> Result<(Option<Label>, Vec<Label>), WebError> {
    let storage = state.api().storage();
    let href = |key: &str, value: &str| {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair(key, value)
            .finish();
        format!("/?{query}")
    };
    let group = match record.group {
        Some(id) => storage
            .groups(account)
            .await?
            .into_iter()
            .find(|group| group.id == id)
            .map(|group| Label {
                href: href("group", &id.get().to_string()),
                name: group.name,
            }),
        None => None,
    };
    let ids: BTreeSet<TagId> = storage
        .monitor_tags(account)
        .await?
        .into_iter()
        .filter(|(monitor, _)| *monitor == record.monitor.id)
        .map(|(_, tag)| tag)
        .collect();
    let tags = storage
        .tags(account)
        .await?
        .into_iter()
        .filter(|tag| ids.contains(&tag.id))
        .map(|tag| Label {
            href: href("tag", &tag.name),
            name: tag.name,
        })
        .collect();
    Ok((group, tags))
}

/// `GET /monitors/{id}/series.json?range=`: response times for the chart,
/// as parallel arrays of Unix seconds and milliseconds (`null` for buckets
/// without an up check).
pub(crate) async fn series(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
    Query(query): Query<RangeQuery>,
) -> Result<Response, WebError> {
    let id = MonitorId(path_id(&id)?);
    let api = state.api();
    let range = ChartRange::find(query.range.as_deref());
    let buckets = api
        .storage()
        .series(user.account(), id, range.ending(api.now()), range.width)
        .await?;
    let millis = |d: Option<Duration>| d.map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let t: Vec<i64> = buckets
        .iter()
        .map(|b| b.start.as_unix_millis().div_euclid(1000))
        .collect();
    let avg: Vec<Option<u64>> = buckets.iter().map(|b| millis(b.latency_avg)).collect();
    let max: Vec<Option<u64>> = buckets.iter().map(|b| millis(b.latency_max)).collect();
    Ok(axum::Json(json!({ "t": t, "avg": avg, "max": max })).into_response())
}

/// `GET /monitors/new?type=&name=&url=&host=&port=` or `?copy=`.
pub(crate) async fn new_form(
    State(state): State<WebState>,
    user: SignedIn,
    Query(query): Query<NewQuery>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let filled = query.is_filled();
    let original = match query.copy.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(id) => {
            let id = MonitorId(path_id(id)?);
            Some(state.api().storage().monitor(user.account(), id).await?)
        }
    };
    let (form, channels) = match &original {
        Some(original) => copy_form(&state, &user, original).await?,
        // A monitor no channel alerts for fails silently, so all are
        // ticked to begin with.
        None => (
            query.form(),
            channel_choices(&state, &user, |channel| channel.enabled).await?,
        ),
    };
    let (groups, tag_names) = labels::suggestions(&state, user.account()).await?;
    let agents = agent_choices(&state, &user).await?;
    html(&FormPage {
        layout: Layout::signed_in("New monitor", "monitors", &user),
        form,
        errors: FieldErrors::default(),
        action: "/monitors".to_owned(),
        cancel: "/".to_owned(),
        editing: None,
        filled,
        copied: original.as_ref().map(Copied::of),
        groups,
        tag_names,
        agents,
        channels: Some(channels),
    })
}

/// The form for a copy of one of the account's monitors, and its channels:
/// everything but its secrets, its history and whether it is paused.
async fn copy_form(
    state: &WebState,
    user: &SignedIn,
    original: &MonitorRecord,
) -> Result<(MonitorForm, Vec<ChannelLink>), WebError> {
    let storage = state.api().storage();
    let account = user.account();
    let id = original.monitor.id;
    let mut form = MonitorForm::copy_of(&original.monitor);
    let monitors = storage.monitors(account).await?;
    let taken = monitors
        .iter()
        .map(|record| record.monitor.name.as_str())
        .collect();
    form.name = copy_name(&original.monitor.name, &taken);
    (form.group, form.tags) = Labels::of(state, account, id, original.group).await?;
    form.runs_from = original.location.map(|agent| agent.get().to_string());
    let linked: BTreeSet<ChannelId> = storage
        .monitor_channels(account, id)
        .await?
        .into_iter()
        .map(|channel| channel.id)
        .collect();
    let channels = channel_choices(state, user, |channel| linked.contains(&channel.id)).await?;
    Ok((form, channels))
}

/// `GET /monitors/check-fields?type=`: the fields for a check type.
pub(crate) async fn check_fields(
    user: SignedIn,
    Query(query): Query<TypeQuery>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let mut form = MonitorForm::new(query.kind.as_deref().unwrap_or("http"));
    form.has_ping_url = query.ping.is_some();
    html(&CheckFields {
        form,
        errors: FieldErrors::default(),
    })
}

/// Starts a check of a monitor that was just added, changed or resumed, so
/// nobody waits for its next turn. Returns whether there is one to start.
fn check_saved(state: &WebState, user: &SignedIn, record: &MonitorRecord) -> bool {
    let can = checks::can_check(record);
    if can {
        checks::soon(state, user, vec![record.monitor.id]);
    }
    can
}

/// `POST /monitors`.
pub(crate) async fn create(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Form(form): Form<MonitorForm>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let (groups, tag_names) = labels::suggestions(&state, user.account()).await?;
    let agents = agent_choices(&state, &user).await?;
    let mut ticked = form.channels();
    let channels = channel_choices(&state, &user, |channel| ticked.contains(&channel.id)).await?;
    // One deleted while the form was open must not cost it the others.
    ticked.retain(|id| channels.iter().any(|channel| channel.id == id.get()));
    let original = match form.copied_id() {
        // Only for the form's words, so one deleted meanwhile is no error.
        Some(id) => state.api().storage().monitor(user.account(), id).await.ok(),
        None => None,
    };
    let invalid = |mut form: MonitorForm, errors: FieldErrors| {
        if let Some(original) = &original {
            form.still_withheld(&original.monitor);
        }
        html_with(
            StatusCode::UNPROCESSABLE_ENTITY,
            &FormPage {
                layout: Layout::signed_in("New monitor", "monitors", &user),
                form,
                errors,
                action: "/monitors".to_owned(),
                cancel: "/".to_owned(),
                editing: None,
                filled: true,
                copied: original.as_ref().map(Copied::of),
                groups: groups.clone(),
                tag_names: tag_names.clone(),
                agents: agents.clone(),
                channels: Some(channels.clone()),
            },
        )
    };
    let (monitor, labels, location) = match checked(&form, MonitorId(0), false, None, None) {
        Ok(checked) => checked,
        Err(errors) => return invalid(form, errors),
    };
    let full = labels.limits(&state, user.account()).await?;
    if !full.is_empty() {
        return invalid(form, full);
    }
    let location = location.flatten();
    let (record, ping) =
        match actions::create_monitor_at(state.api(), &user, monitor, location).await {
            Ok(created) => created,
            Err(error) if error.status() == StatusCode::UNPROCESSABLE_ENTITY => {
                return invalid(form, FieldErrors::form(sentence(error.message())));
            }
            Err(error) => return Err(error.into()),
        };
    let id = record.monitor.id;
    let mut labels_failed = !labels.apply(&state, &user, id).await;
    if !ticked.is_empty()
        && let Err(error) = actions::set_monitor_channels(state.api(), &user, id, ticked).await
    {
        tracing::warn!(%error, monitor = id.get(), "could not give a new monitor its channels");
        labels_failed = true;
    }
    let name = &record.monitor.name;
    let added = Notice::good(if check_saved(&state, &user, &record) {
        format!("{name} is added. Its first check is running now.")
    } else if record.monitor.check.is_active() {
        format!("{name} is added. Its agent checks it as soon as it next asks for work.")
    } else {
        format!("{name} is added. It waits for its first ping.")
    });
    match ping {
        // Shown once, so render it now rather than redirecting.
        Some(secret) => {
            // Read again, as it has its group by now.
            let record = state.api().storage().monitor(user.account(), id).await;
            let record = record.map_err(WebError::from);
            let page = with_fresh_ping(&state, &user, record, id, &secret, labels_failed).await;
            Ok(added.waiting(&state, page))
        }
        None => {
            let page = see_other(&headers, &saved_location(id, labels_failed));
            Ok(added.waiting(&state, page))
        }
    }
}

/// The form's monitor and labels, or every field error in both.
fn checked(
    form: &MonitorForm,
    id: MonitorId,
    paused: bool,
    existing: Option<&uptimefish_core::Monitor>,
    current_tags: Option<&str>,
) -> Result<(uptimefish_core::Monitor, Labels, Option<Option<LocationId>>), FieldErrors> {
    let monitor = form.to_monitor(id, paused, existing);
    let labels = Labels::parse(&form.group, &form.tags, current_tags);
    let location = runs_from(form);
    let mut errors = FieldErrors::default();
    let monitor = monitor.map_err(|more| errors.extend(more));
    let labels = labels.map_err(|more| errors.extend(more));
    let location = location.map_err(|more| errors.extend(more));
    match (monitor, labels, location) {
        (Ok(monitor), Ok(labels), Ok(location)) => Ok((monitor, labels, location)),
        _ => Err(errors),
    }
}

/// `text` with HTML's special characters escaped.
fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// Where a saved monitor's page is, flagging a group or tags that could
/// not be applied so the page can say so.
fn saved_location(id: MonitorId, labels_failed: bool) -> String {
    if labels_failed {
        format!("/monitors/{}?labels=failed", id.get())
    } else {
        format!("/monitors/{}", id.get())
    }
}

/// The monitor's page showing a newly issued ping URL, at the monitor's
/// own address. The URL is shown only once, so this never fails: if the
/// page cannot be loaded or rendered, the URL is shown on its own.
async fn with_fresh_ping(
    state: &WebState,
    user: &SignedIn,
    record: Result<MonitorRecord, WebError>,
    id: MonitorId,
    secret: &PingSecret,
    labels_failed: bool,
) -> Response {
    let page = match still_heartbeat(record) {
        Ok(record) => {
            monitor_page(state, user, &record, &RangeQuery::default(), Some(secret)).await
        }
        Err(error) => Err(error),
    };
    let page = page.map(|mut page| {
        page.labels_failed = labels_failed;
        page
    });
    fresh_ping_response(
        page,
        Layout::signed_in("Ping URL", "monitors", user),
        id,
        secret.ping_url(),
        labels_failed,
    )
}

/// The record, if it is still a heartbeat monitor. An edit can turn the
/// monitor into another type between issuing its token and reading it
/// back; its page would then have no ping section, and the URL would be
/// lost.
fn still_heartbeat(record: Result<MonitorRecord, WebError>) -> Result<MonitorRecord, WebError> {
    match record {
        Ok(record) if matches!(record.monitor.check, Check::Heartbeat(_)) => Ok(record),
        Ok(_) => Err(WebError::bad_request(
            "the monitor is no longer a heartbeat monitor",
        )),
        Err(error) => Err(error),
    }
}

/// Renders `page` when it shows the new URL, or the URL alone otherwise.
fn fresh_ping_response(
    page: Result<MonitorPage, WebError>,
    fallback: Layout,
    id: MonitorId,
    url: &str,
    labels_failed: bool,
) -> Response {
    let shown = page.and_then(|page| {
        if page.ping.as_ref().is_some_and(|ping| ping.fresh) {
            html(&page)
        } else {
            Err(WebError::bad_request("the page has no new ping URL"))
        }
    });
    let mut response = match shown {
        Ok(response) => response,
        Err(error) => {
            tracing::warn!(
                %error,
                monitor = id.get(),
                "could not load the page for a new ping URL; showing the URL alone"
            );
            let alone = PingIssued {
                layout: fallback,
                id: id.get(),
                url: url.to_owned(),
                labels_failed,
            };
            html(&alone).unwrap_or_else(|error| {
                tracing::error!(%error, "could not render the ping URL page");
                // Escaped HTML, not plain text: htmx may swap it into the page.
                Html(format!(
                    "<p>Monitor saved. Copy this ping URL now; it is shown only once:</p>                     <pre>{}</pre>",
                    escape_html(url)
                ))
                .into_response()
            })
        }
    };
    if let Ok(value) = HeaderValue::from_str(&format!("/monitors/{}", id.get())) {
        response.headers_mut().insert("hx-push-url", value);
    }
    response
}

/// `GET /monitors/{id}/edit`.
pub(crate) async fn edit_form(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let id = path_id(&id)?;
    let record = state
        .api()
        .storage()
        .monitor(user.account(), MonitorId(id))
        .await?;
    let mut form = MonitorForm::from_monitor(&record.monitor);
    form.has_ping_url = record.has_ping_token;
    (form.group, form.tags) =
        Labels::of(&state, user.account(), record.monitor.id, record.group).await?;
    form.runs_from = Some(
        record
            .location
            .map_or_else(|| "server".to_owned(), |agent| agent.get().to_string()),
    );
    let (groups, tag_names) = labels::suggestions(&state, user.account()).await?;
    let agents = agent_choices(&state, &user).await?;
    html(&FormPage {
        layout: Layout::signed_in(format!("Edit {}", record.monitor.name), "monitors", &user),
        form,
        errors: FieldErrors::default(),
        action: format!("/monitors/{id}"),
        cancel: format!("/monitors/{id}"),
        editing: Some(record.monitor.name),
        filled: true,
        copied: None,
        groups,
        tag_names,
        agents,
        channels: None,
    })
}

/// `POST /monitors/{id}`: saves the edit form.
pub(crate) async fn update(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<MonitorForm>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let id = path_id(&id)?;
    let existing = state
        .api()
        .storage()
        .monitor(user.account(), MonitorId(id))
        .await?;
    let (groups, tag_names) = labels::suggestions(&state, user.account()).await?;
    let agents = agent_choices(&state, &user).await?;
    let invalid = |mut form: MonitorForm, errors: FieldErrors| {
        form.has_ping_url = existing.has_ping_token;
        html_with(
            StatusCode::UNPROCESSABLE_ENTITY,
            &FormPage {
                layout: Layout::signed_in(
                    format!("Edit {}", existing.monitor.name),
                    "monitors",
                    &user,
                ),
                form,
                errors,
                action: format!("/monitors/{id}"),
                cancel: format!("/monitors/{id}"),
                editing: Some(existing.monitor.name.clone()),
                filled: true,
                copied: None,
                groups: groups.clone(),
                tag_names: tag_names.clone(),
                agents: agents.clone(),
                channels: None,
            },
        )
    };
    let (_, current_tags) =
        Labels::of(&state, user.account(), existing.monitor.id, existing.group).await?;
    let (monitor, labels, location) = match checked(
        &form,
        MonitorId(id),
        existing.monitor.paused,
        Some(&existing.monitor),
        Some(&current_tags),
    ) {
        Ok(checked) => checked,
        Err(errors) => return invalid(form, errors),
    };
    let full = labels.limits(&state, user.account()).await?;
    if !full.is_empty() {
        return invalid(form, full);
    }
    let (record, ping) =
        match actions::update_monitor_at(state.api(), &user, monitor, None, location).await {
            Ok(updated) => updated,
            Err(error) if error.status() == StatusCode::UNPROCESSABLE_ENTITY => {
                return invalid(form, FieldErrors::form(sentence(error.message())));
            }
            Err(error) => return Err(error.into()),
        };
    let labels_failed = !labels.apply(&state, &user, record.monitor.id).await;
    let id = record.monitor.id;
    // What it checks, or where from, is new, so its last result says
    // nothing about it.
    let checks_anew =
        record.monitor.check != existing.monitor.check || record.location != existing.location;
    let name = &record.monitor.name;
    let saved = Notice::good(if checks_anew && check_saved(&state, &user, &record) {
        format!("{name} is saved and being checked now.")
    } else {
        format!("{name} is saved.")
    });
    match ping {
        Some(secret) => {
            // Read again, as it has its group by now.
            let record = state.api().storage().monitor(user.account(), id).await;
            let record = record.map_err(WebError::from);
            let page = with_fresh_ping(&state, &user, record, id, &secret, labels_failed).await;
            Ok(saved.waiting(&state, page))
        }
        None => {
            let page = see_other(&headers, &saved_location(id, labels_failed));
            Ok(saved.waiting(&state, page))
        }
    }
}

/// `POST /monitors/{id}/pause`.
pub(crate) async fn pause(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    set_paused(&state, &user, &headers, &id, true).await
}

/// `POST /monitors/{id}/resume`.
pub(crate) async fn resume(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    set_paused(&state, &user, &headers, &id, false).await
}

async fn set_paused(
    state: &WebState,
    user: &SignedIn,
    headers: &HeaderMap,
    id: &str,
    paused: bool,
) -> Result<Response, WebError> {
    let id = path_id(id)?;
    let done = actions::set_paused(state.api(), user, MonitorId(id), paused)
        .await
        .map_err(WebError::from)
        .map(|record| {
            let checking = !paused && check_saved(state, user, &record);
            let name = record.monitor.name;
            if paused {
                Notice::good(format!("{name} is paused: no checks, no alerts."))
                    .undo("Resume", format!("/monitors/{id}/resume"))
            } else {
                let words = if checking || record.location.is_some() {
                    format!("{name} is being checked again.")
                } else {
                    format!("{name} is on again and waits for its next ping.")
                };
                Notice::good(words)
                    .undo("Pause", format!("/monitors/{id}/pause"))
                    .checking(checking)
            }
        });
    notice::respond(state, headers, &format!("/monitors/{id}"), done)
}

/// `POST /monitors/{id}/check`: checks it now and says how that went.
pub(crate) async fn check(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    let id = path_id(&id)?;
    let done = check_now(&state, &user, MonitorId(id)).await;
    notice::respond(&state, &headers, &format!("/monitors/{id}"), done)
}

async fn check_now(state: &WebState, user: &SignedIn, id: MonitorId) -> Result<Notice, WebError> {
    let record = state.api().storage().monitor(user.account(), id).await?;
    Ok(checks::check(state, user, &record).await?)
}

/// `GET /monitors/{id}/delete`: asks first.
pub(crate) async fn confirm_delete(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let id = path_id(&id)?;
    let record = state
        .api()
        .storage()
        .monitor(user.account(), MonitorId(id))
        .await?;
    html(&Confirm {
        layout: Layout::signed_in(
            format!("Delete {}?", record.monitor.name),
            "monitors",
            &user,
        ),
        message: format!(
            "This deletes “{}” with all its check results and incidents. It cannot be undone.{}",
            record.monitor.name,
            if record.monitor.paused {
                ""
            } else {
                " To stop its checks but keep its history, pause it instead."
            }
        ),
        action: format!("/monitors/{id}/delete"),
        button: "Delete monitor",
        cancel: format!("/monitors/{id}"),
    })
}

/// `POST /monitors/{id}/delete`.
pub(crate) async fn delete(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    let id = path_id(&id)?;
    let monitor = state
        .api()
        .storage()
        .monitor(user.account(), MonitorId(id))
        .await?
        .monitor;
    actions::delete_monitor(state.api(), &user, MonitorId(id)).await?;
    Ok(Notice::good(format!("{} is deleted.", monitor.name))
        .waiting(&state, see_other(&headers, "/")))
}

/// `POST /monitors/{id}/ping-token`: issues a new ping URL and shows it
/// once; the old one stops working.
pub(crate) async fn new_ping_token(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    let id = MonitorId(path_id(&id)?);
    let secret = actions::new_monitor_ping_token(state.api(), &user, id).await?;
    // The token is issued: from here on, nothing may stop the URL showing.
    let record = state
        .api()
        .storage()
        .monitor(user.account(), id)
        .await
        .map_err(WebError::from);
    Ok(with_fresh_ping(&state, &user, record, id, &secret, false).await)
}

/// `POST /monitors/{id}/channels`: the channels that alert for the
/// monitor, from ticked `channel` boxes.
pub(crate) async fn set_channels(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Result<Response, WebError> {
    let id = path_id(&id)?;
    let done = save_channels(&state, &user, MonitorId(id), fields).await;
    notice::respond(&state, &headers, &format!("/monitors/{id}"), done)
}

async fn save_channels(
    state: &WebState,
    user: &SignedIn,
    id: MonitorId,
    fields: Vec<(String, String)>,
) -> Result<Notice, WebError> {
    let mut ids = BTreeSet::new();
    for (name, value) in fields {
        if name == "channel" {
            ids.insert(ChannelId(value.parse().map_err(|_| WebError::not_found())?));
        }
    }
    actions::set_monitor_channels(state.api(), user, id, ids).await?;
    let linked = state
        .api()
        .storage()
        .monitor_channels(user.account(), id)
        .await?;
    Ok(if linked.iter().any(|channel| channel.enabled) {
        Notice::good("Alerts saved.")
    } else {
        Notice::info("Alerts saved. Nobody is told when this monitor goes down.")
    })
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt;

    use super::*;

    async fn body(response: Response) -> String {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// The ping URL is shown only once, so a monitor page that fails to
    /// load right after issuing it must not swallow it.
    #[tokio::test]
    async fn a_page_that_fails_to_load_still_shows_the_new_ping_url() {
        let url = "https://uptime.example/ping/uw_fresh_token";
        let response = fresh_ping_response(
            Err(WebError::not_found()),
            Layout::bare("Ping URL"),
            MonitorId(7),
            url,
            false,
        );
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get("hx-push-url").unwrap(),
            "/monitors/7"
        );
        let text = body(response).await;
        assert!(text.contains(url), "{text}");
        assert!(text.contains("href=\"/monitors/7\""), "{text}");
        assert!(!text.contains("could not be applied"), "{text}");
    }

    /// A group or tags that could not be applied are reported to the
    /// person who saved, not only logged.
    #[tokio::test]
    async fn the_ping_url_page_warns_when_labels_were_not_applied() {
        let response = fresh_ping_response(
            Err(WebError::not_found()),
            Layout::bare("Ping URL"),
            MonitorId(7),
            "https://uptime.example/ping/uw_fresh_token",
            true,
        );
        let text = body(response).await;
        assert!(text.contains("could not be applied"), "{text}");
    }

    fn record(check: Check) -> MonitorRecord {
        MonitorRecord {
            account: uptimefish_storage::AccountId(1),
            monitor: uptimefish_core::Monitor {
                id: MonitorId(7),
                name: "Job".to_owned(),
                check,
                interval: uptimefish_core::Interval::from_secs(60).unwrap(),
                timeout: Duration::from_secs(10),
                failure_threshold: std::num::NonZeroU32::new(1).unwrap(),
                paused: false,
            },
            group: None,
            location: None,
            created_at: Timestamp::from_unix_millis(0),
            updated_at: Timestamp::from_unix_millis(0),
            has_ping_token: true,
            last_ping_at: None,
        }
    }

    /// An edit can turn the monitor into another type between issuing
    /// its token and reading it back. Its page would show no ping URL, so
    /// the URL must be shown on its own instead.
    #[test]
    fn a_monitor_no_longer_a_heartbeat_gets_the_url_alone() {
        let heartbeat = Check::Heartbeat(uptimefish_core::HeartbeatCheck {
            grace: Duration::from_secs(60),
        });
        assert!(still_heartbeat(Ok(record(heartbeat))).is_ok());
        let http = Check::Http(uptimefish_core::HttpCheck::get(
            url::Url::parse("https://shop.example/").unwrap(),
        ));
        assert!(still_heartbeat(Ok(record(http))).is_err());
        assert!(still_heartbeat(Err(WebError::not_found())).is_err());
    }

    #[test]
    fn the_last_resort_page_escapes_the_url() {
        assert_eq!(
            escape_html("https://x.example/a&amp;b/<p>\"'"),
            "https://x.example/a&amp;amp;b/&lt;p&gt;&quot;&#39;"
        );
    }

    #[test]
    fn figures_say_what_is_behind_them() {
        let note = |checks, up| checks_note(Uptime { checks, up });
        assert_eq!(note(0, 0), "No checks");
        assert_eq!(note(1, 1), "1 check, passed");
        assert_eq!(note(1, 0), "1 of 1 failed");
        assert_eq!(note(999, 999), "All 999 checks passed");
        assert_eq!(note(1_234_567, 1_233_567), "1,000 of 1,234,567 failed");
    }

    #[test]
    fn long_checks_are_in_seconds() {
        let words = |ms| took(Duration::from_millis(ms));
        assert_eq!(words(999), "999 ms");
        assert_eq!(words(1000), "1 s");
        assert_eq!(words(1254), "1.25 s");
        assert_eq!(words(10_000), "10 s");
    }

    #[test]
    fn a_failed_label_save_is_flagged_in_the_redirect() {
        assert_eq!(saved_location(MonitorId(3), false), "/monitors/3");
        assert_eq!(
            saved_location(MonitorId(3), true),
            "/monitors/3?labels=failed"
        );
    }
}
