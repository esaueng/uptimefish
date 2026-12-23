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
use uptimefish_core::{Check, JsonExpect, LocationId, MonitorId, Timestamp};
use uptimefish_storage::{
    Channel, ChannelId, MaintenanceFilter, MaintenanceWindow, MonitorRecord, Page, TimeRange,
    Uptime,
};

use super::dashboard::When;
use super::incidents::{IncidentRow, incident_rows};
use super::{Confirm, StatusView, html, html_with, states, status_of};
use crate::auth::{SignedIn, see_other};
use crate::done::said;
use crate::error::{WebError, headline, sentence};
use crate::format::{self, Stamp};
use crate::forms::FieldErrors;
use crate::forms::channel::kind_label as channel_kind_label;
use crate::forms::labels::{self, Labels};
use crate::forms::monitor::{MonitorForm, kind_label, target};
use crate::layout::Layout;
use crate::state::WebState;
use crate::strip::{self, CheckKind, Strip, StripCheck};

/// Recent checks listed on a monitor's page; the strip shows more.
const RECENT_CHECKS: usize = 15;
/// Incidents shown on a monitor's page.
const RECENT_INCIDENTS: u32 = 10;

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
    /// `failed` after a save whose group, tags or channels could not be
    /// applied.
    labels: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct TypeQuery {
    #[serde(rename = "type")]
    kind: Option<String>,
    /// Set while editing a monitor that has a ping URL.
    ping: Option<String>,
}

/// `GET /monitors/new`'s query: the check type, and starting values for a
/// few fields, as the private networks page links with for a device.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct NewQuery {
    #[serde(rename = "type")]
    kind: Option<String>,
    name: Option<String>,
    url: Option<String>,
    host: Option<String>,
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
                .map(str::to_owned)
                .unwrap_or_default()
        };
        form.name = start(&self.name);
        form.url = start(&self.url);
        form.host = start(&self.host);
        form
    }
}

/// A link to a chart range.
pub(crate) struct RangeLink {
    pub href: String,
    /// Its response times, for chart.js to change the range in place.
    pub series: String,
    pub label: &'static str,
    pub current: bool,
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
pub(crate) struct UptimeFigure {
    pub label: &'static str,
    pub value: String,
    /// The checks behind it, in words.
    pub note: String,
}

/// The checks behind an uptime figure: a percentage says little about one
/// failure in ten or in ten thousand.
fn uptime_note(uptime: Uptime) -> String {
    let failed = uptime.checks.saturating_sub(uptime.up);
    let checks = grouped(uptime.checks);
    match (uptime.checks, failed) {
        (0, _) => "No checks yet".to_owned(),
        (1, 0) => "1 check, passed".to_owned(),
        (_, 0) => format!("All {checks} checks passed"),
        _ => format!("{} of {checks} failed", grouped(failed)),
    }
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
        Check::Tls(tls) => figures.push(Figure::new(
            "Warns",
            match tls.min_days_remaining {
                1 => "1 day before it expires".to_owned(),
                days => format!("{days} days before it expires"),
            },
        )),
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

/// One check result.
pub(crate) struct CheckRow {
    pub at: Stamp,
    pub up: bool,
    pub outcome: String,
    pub elapsed: String,
    pub tls_days: Option<u32>,
}

/// A heartbeat monitor's ping URL: the full URL right after it was issued,
/// otherwise with the token hidden, since only its hash is stored.
pub(crate) struct PingView {
    pub url: String,
    pub fresh: bool,
    pub has_token: bool,
    /// `None` until the first ping.
    pub last_ping: Option<Stamp>,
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
    target: String,
    /// The target as a link, for one a browser can open.
    target_url: Option<String>,
    status: StatusView,
    since: Option<When>,
    paused: bool,
    strip: Strip,
    /// When the strip's oldest and newest checks ran.
    strip_span: Option<(When, When)>,
    avg: Option<String>,
    ranges: Vec<RangeLink>,
    range_label: &'static str,
    series_url: String,
    /// Whether it has response times to draw: a job that pings has none.
    timed: bool,
    uptimes: Vec<UptimeFigure>,
    settings: Vec<Figure>,
    checks: Vec<CheckRow>,
    incidents: Vec<IncidentRow>,
    tls_days: Option<u32>,
    ping: Option<PingView>,
    channels: Vec<ChannelLink>,
    group: Option<String>,
    tags: Vec<String>,
    /// The maintenance window it is in, or the next one planned.
    maintenance: Option<MaintenanceNote>,
    /// The last save could not apply the requested group, tags or channels.
    labels_failed: bool,
    /// Said in place of the results until there are any.
    first_check: &'static str,
    /// How soon the first check runs, when this server runs it.
    first_check_within: Option<String>,
}

impl MonitorPage {
    /// Whether no enabled channel alerts for it, so an outage goes unseen.
    fn alerts_nobody(&self) -> bool {
        !self.paused && !self.channels.iter().any(|c| c.linked && c.enabled)
    }

    /// The incident it is down for.
    fn open_incident(&self) -> Option<&IncidentRow> {
        self.incidents.first().filter(|incident| incident.open)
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

    /// How often the page brings news by itself: sooner for a new monitor's
    /// first result than for a recovery, never when it is up or paused.
    fn refresh_seconds(&self) -> Option<u32> {
        match self.status.class {
            "pending" => Some(10),
            "down" => Some(30),
            _ => None,
        }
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
    let mut page = monitor_page(&state, &user, &record, query.range.as_deref(), None).await?;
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
    range: Option<&str>,
    fresh_ping: Option<&PingSecret>,
) -> Result<MonitorPage, WebError> {
    let api = state.api();
    let storage = api.storage();
    let account = user.account();
    let monitor = &record.monitor;
    let id = monitor.id;
    let now = api.now();
    let range = ChartRange::find(range);
    let states = states(storage.as_ref(), account).await?;
    let monitor_state = states.get(&id);

    let mut uptimes = Vec::with_capacity(RANGES.len());
    for figure in RANGES {
        let uptime = storage.uptime(account, id, figure.ending(now)).await?;
        uptimes.push(UptimeFigure {
            label: figure.key,
            value: format::uptime(uptime),
            note: uptime_note(uptime),
        });
    }

    let recent = storage
        .results(
            account,
            id,
            RANGES[3].ending(now),
            Page::first(strip::STRIP_CHECKS as u32),
        )
        .await?;
    let windows: Vec<MaintenanceWindow> = storage
        .maintenance_windows(account, MaintenanceFilter::All, Page::first(200))
        .await?
        .into_iter()
        .filter(|window| window.monitors.contains(&id))
        .collect();
    let in_window = |at: Timestamp| windows.iter().any(|window| window.is_active(at));
    let strip_checks: Vec<StripCheck> = recent
        .iter()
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
    let up_latencies: Vec<Duration> = strip_checks
        .iter()
        .filter(|check| check.kind == CheckKind::Up)
        .map(|check| check.latency)
        .collect();
    let avg = (monitor.check.is_active() && !up_latencies.is_empty())
        .then(|| took(up_latencies.iter().sum::<Duration>() / up_latencies.len() as u32));
    let tls_days = match monitor.check {
        Check::Tls(_) => recent.iter().find_map(|result| result.tls_days_remaining),
        _ => None,
    };
    let checks = recent
        .into_iter()
        .take(RECENT_CHECKS)
        .map(|result| CheckRow {
            at: Stamp(result.started_at),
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
        })
        .collect();

    let incidents = storage
        .monitor_incidents(account, id, Page::first(RECENT_INCIDENTS))
        .await?;
    let names = std::iter::once((id, monitor.name.clone())).collect();
    let incidents = incident_rows(incidents, &names, now);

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
            last_ping: record.last_ping_at.map(Stamp),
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

    let mut settings = vec![Figure::new(
        if monitor.check.is_active() {
            "Checked every"
        } else {
            "Runs every"
        },
        format::duration(monitor.interval.duration()),
    )];
    if monitor.check.is_active() {
        settings.push(Figure::new(
            "Gives up after",
            format::duration(monitor.timeout),
        ));
    }
    if let Some(agent) = record.location
        && let Ok(agent) = storage.agent(account, agent).await
    {
        settings.push(Figure::new("Runs from", format!("Agent {}", agent.name)));
    }
    settings.extend(expectations(&monitor.check));
    settings.push(Figure::new(
        "Down after",
        match monitor.failure_threshold.get() {
            1 => "1 failed check".to_owned(),
            n => format!("{n} failed checks in a row"),
        },
    ));

    let maintenance = windows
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
        });
    let changed = monitor_state.and_then(|state| state.since);
    let (status, since) = match &maintenance {
        _ if monitor.paused => (StatusView::of(status_of(record, monitor_state)), None),
        Some(note) if note.active => (StatusView::MAINTENANCE, Some(note.starts)),
        _ => (StatusView::of(status_of(record, monitor_state)), changed),
    };
    let (group, tags) = Labels::of(state, account, id, record.group).await?;
    Ok(MonitorPage {
        group: (!group.is_empty()).then_some(group),
        tags: tags
            .split(", ")
            .filter(|tag| !tag.is_empty())
            .map(str::to_owned)
            .collect(),
        maintenance,
        labels_failed: false,
        first_check: if monitor.paused {
            "No checks yet."
        } else if !monitor.check.is_active() {
            "Waiting for the first ping. It will show up here by itself."
        } else {
            "Waiting for the first check. It will show up here by itself."
        },
        // An agent's checks start when it next asks for its work.
        first_check_within: (!monitor.paused
            && monitor.check.is_active()
            && record.location.is_none())
        .then(|| format::duration(monitor.interval.duration())),
        layout: Layout::signed_in(monitor.name.clone(), "monitors", user),
        id: id.get(),
        name: monitor.name.clone(),
        kind: kind_label(&monitor.check),
        target: target(&monitor.check),
        target_url: monitor.check.http().map(|http| http.url.to_string()),
        status,
        since: since.map(|at| When::of(now, at)),
        paused: monitor.paused,
        strip: strip::strip(&strip_checks),
        strip_span,
        avg,
        ranges: RANGES
            .into_iter()
            .map(|link| RangeLink {
                href: format!("/monitors/{}?range={}", id.get(), link.key),
                series: format!("/monitors/{}/series.json?range={}", id.get(), link.key),
                label: link.label,
                current: link == range,
            })
            .collect(),
        range_label: range.label,
        series_url: format!("/monitors/{}/series.json?range={}", id.get(), range.key),
        timed: monitor.check.is_active(),
        uptimes,
        settings,
        checks,
        incidents,
        tls_days,
        ping,
        channels,
    })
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

/// `GET /monitors/new?type=&name=&url=&host=`.
pub(crate) async fn new_form(
    State(state): State<WebState>,
    user: SignedIn,
    Query(query): Query<NewQuery>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let (groups, tag_names) = labels::suggestions(&state, user.account()).await?;
    let agents = agent_choices(&state, &user).await?;
    html(&FormPage {
        layout: Layout::signed_in("New monitor", "monitors", &user),
        form: query.form(),
        errors: FieldErrors::default(),
        action: "/monitors".to_owned(),
        cancel: "/".to_owned(),
        editing: None,
        groups,
        tag_names,
        agents,
        // A monitor no channel alerts for fails silently, so all are
        // ticked to begin with.
        channels: Some(channel_choices(&state, &user, |channel| channel.enabled).await?),
    })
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
    let invalid = |form: MonitorForm, errors: FieldErrors| {
        html_with(
            StatusCode::UNPROCESSABLE_ENTITY,
            &FormPage {
                layout: Layout::signed_in("New monitor", "monitors", &user),
                form,
                errors,
                action: "/monitors".to_owned(),
                cancel: "/".to_owned(),
                editing: None,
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
    match ping {
        // Shown once, so render it now rather than redirecting.
        Some(secret) => {
            Ok(with_fresh_ping(&state, &user, Ok(record), id, &secret, labels_failed).await)
        }
        None => Ok(saved(&headers, id, labels_failed, "monitor-created")),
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

/// To a saved monitor's page, which says so, or warns of a group, tags or
/// channels that could not be applied.
fn saved(headers: &HeaderMap, id: MonitorId, labels_failed: bool, code: &'static str) -> Response {
    let page = format!("/monitors/{}", id.get());
    if labels_failed {
        see_other(headers, &format!("{page}?labels=failed"))
    } else {
        said(see_other(headers, &page), code)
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
        Ok(record) => monitor_page(state, user, &record, None, Some(secret)).await,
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
    match ping {
        Some(secret) => {
            Ok(with_fresh_ping(&state, &user, Ok(record), id, &secret, labels_failed).await)
        }
        None => Ok(saved(&headers, id, labels_failed, "monitor-saved")),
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
    actions::set_paused(state.api(), user, MonitorId(id), paused).await?;
    let code = if paused {
        "monitor-paused"
    } else {
        "monitor-resumed"
    };
    Ok(said(see_other(headers, &format!("/monitors/{id}")), code))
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
    actions::delete_monitor(state.api(), &user, MonitorId(id)).await?;
    Ok(said(see_other(&headers, "/"), "monitor-deleted"))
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
    let mut ids = BTreeSet::new();
    for (name, value) in fields {
        if name == "channel" {
            ids.insert(ChannelId(value.parse().map_err(|_| WebError::not_found())?));
        }
    }
    actions::set_monitor_channels(state.api(), &user, MonitorId(id), ids).await?;
    Ok(said(
        see_other(&headers, &format!("/monitors/{id}")),
        "alerts-saved",
    ))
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
        let note = |checks, up| uptime_note(Uptime { checks, up });
        assert_eq!(note(0, 0), "No checks yet");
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
        let to = |failed| {
            let response = saved(&HeaderMap::new(), MonitorId(3), failed, "monitor-saved");
            response.headers()["location"].to_str().unwrap().to_owned()
        };
        assert_eq!(to(false), "/monitors/3");
        assert_eq!(to(true), "/monitors/3?labels=failed");
    }
}
