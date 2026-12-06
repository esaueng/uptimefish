//! The dashboard: every monitor with its status, 24-hour uptime, last
//! response time and a sparkline. Its rows refresh by polling a fragment.

use std::time::Duration;

use askama::Template;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Redirect, Response};
use uptimeworker_core::Timestamp;
use uptimeworker_storage::{MonitorRecord, Page, TimeRange};

use super::{StatusView, html, public, states, status_of};
use crate::auth::SignedIn;
use crate::error::WebError;
use crate::format;
use crate::forms::monitor::{kind_label, target};
use crate::layout::Layout;
use crate::state::WebState;

const DAY: Duration = Duration::from_secs(86_400);
/// Sparkline buckets: one per hour of the last day.
const SPARK_WIDTH: Duration = Duration::from_secs(3_600);

/// One monitor's row.
pub(crate) struct MonitorRow {
    pub id: u64,
    pub name: String,
    pub kind: &'static str,
    pub target: String,
    pub status: StatusView,
    pub uptime: String,
    pub last_response: String,
    pub last_checked: String,
    pub sparkline: Option<String>,
}

#[derive(Template)]
#[template(path = "dashboard.html")]
struct Dashboard {
    layout: Layout,
    rows: Vec<MonitorRow>,
    counts: Counts,
}

#[derive(Template)]
#[template(path = "dashboard_rows.html")]
struct Rows {
    rows: Vec<MonitorRow>,
}

/// How many monitors have each status.
#[derive(Debug, Default)]
pub(crate) struct Counts {
    pub up: usize,
    pub down: usize,
    pub paused: usize,
    pub pending: usize,
}

/// `GET /`: a status page when the request's host is a page's custom
/// hostname, otherwise the dashboard.
pub(crate) async fn home(
    State(state): State<WebState>,
    mut parts: Parts,
) -> Result<Response, WebError> {
    if let Some(host) = custom_host(&state, &parts.headers) {
        return public::by_hostname(&state, &host).await;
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
    let rows = rows_for(&state, &user).await?;
    let mut counts = Counts::default();
    for row in &rows {
        match row.status.class {
            "up" => counts.up += 1,
            "down" => counts.down += 1,
            "paused" => counts.paused += 1,
            _ => counts.pending += 1,
        }
    }
    html(&Dashboard {
        layout: Layout::signed_in("Monitors", "monitors", &user),
        rows,
        counts,
    })
}

/// `GET /fragments/monitors`: the rows alone, for polling.
pub(crate) async fn rows(
    State(state): State<WebState>,
    user: SignedIn,
) -> Result<Response, WebError> {
    html(&Rows {
        rows: rows_for(&state, &user).await?,
    })
}

/// The request's host, lowercased and without a port, when it is not the
/// service's own host: a candidate custom status-page hostname.
fn custom_host(state: &WebState, headers: &HeaderMap) -> Option<String> {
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

async fn rows_for(state: &WebState, user: &SignedIn) -> Result<Vec<MonitorRow>, WebError> {
    let storage = state.api().storage();
    let account = user.account();
    let now = state.api().now();
    let monitors = storage.monitors(account).await?;
    let states = states(storage.as_ref(), account).await?;
    let mut rows = Vec::with_capacity(monitors.len());
    for record in monitors {
        rows.push(row(state, user, &record, states.get(&record.monitor.id), now).await?);
    }
    Ok(rows)
}

async fn row(
    state: &WebState,
    user: &SignedIn,
    record: &MonitorRecord,
    monitor_state: Option<&uptimeworker_core::MonitorState>,
    now: Timestamp,
) -> Result<MonitorRow, WebError> {
    let storage = state.api().storage();
    let account = user.account();
    let id = record.monitor.id;
    let to = now.saturating_add(Duration::from_millis(1));
    let day = TimeRange::new(
        Timestamp::from_unix_millis(to.as_unix_millis() - DAY.as_millis() as i64),
        to,
    );
    let uptime = storage.uptime(account, id, day).await?;
    let last = storage
        .results(account, id, day, Page::first(1))
        .await?
        .into_iter()
        .next();
    let series = storage.series(account, id, day, SPARK_WIDTH).await?;
    let first_bucket = day.from.as_unix_millis().div_euclid(3_600_000);
    let mut latencies = vec![None; 25];
    for bucket in series {
        let slot = bucket.start.as_unix_millis().div_euclid(3_600_000) - first_bucket;
        if let (Ok(slot), Some(avg)) = (usize::try_from(slot), bucket.latency_avg)
            && let Some(cell) = latencies.get_mut(slot)
        {
            *cell = Some(avg.as_millis() as f64);
        }
    }
    let heartbeat = !record.monitor.check.is_active();
    let (last_response, last_checked) = match (&last, heartbeat) {
        (_, true) => (
            "–".to_owned(),
            record.last_ping_at.map_or_else(
                || "No ping yet".to_owned(),
                |at| format!("Pinged {}", format::ago(now, at)),
            ),
        ),
        (Some(result), false) => (
            if result.outcome.is_up() {
                format::millis(result.elapsed)
            } else {
                "–".to_owned()
            },
            format::ago(now, result.started_at),
        ),
        (None, false) => ("–".to_owned(), "Not checked yet".to_owned()),
    };
    Ok(MonitorRow {
        id: id.get(),
        name: record.monitor.name.clone(),
        kind: kind_label(&record.monitor.check),
        target: target(&record.monitor.check),
        status: StatusView::of(status_of(record, monitor_state)),
        uptime: format::uptime(uptime),
        last_response,
        last_checked,
        sparkline: format::sparkline(&latencies),
    })
}
