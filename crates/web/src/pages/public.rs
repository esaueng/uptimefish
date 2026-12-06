//! Public status pages.
//!
//! Everything here is read with the page's own account and only for the
//! monitors the page lists, so a page can never show another account's data
//! or an unlisted monitor. Monitors appear under their display name (or
//! their name, when the page sets none) and nothing else about them: no
//! URL, host, check type or setting.

use std::time::Duration;

use askama::Template;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, header};
use axum::response::Response;
use uptimeworker_core::{MonitorId, Status, Timestamp};
use uptimeworker_storage::{DayUptime, Page, StatusPage, Uptime};

use super::{StatusView, html, states, status_of};
use crate::assets;
use crate::error::{WebError, sentence};
use crate::format;
use crate::state::WebState;

/// Status pages may be cached briefly, by browsers and shared caches.
pub(crate) const CACHE_CONTROL: &str = "public, max-age=30";
/// Days of uptime bars.
const DAYS: u32 = 90;
/// How far back resolved incidents are listed.
const RECENT: Duration = Duration::from_secs(14 * 86_400);
/// Most incidents listed.
const MAX_INCIDENTS: usize = 20;

/// One day's bar.
pub(crate) struct Bar {
    pub class: &'static str,
    pub title: String,
}

pub(crate) struct PublicMonitor {
    pub name: String,
    pub status: StatusView,
    pub uptime: String,
    pub bars: Vec<Bar>,
}

pub(crate) struct PublicIncident {
    pub monitor: String,
    pub cause: String,
    pub open: bool,
    pub started: String,
    pub resolved: Option<String>,
    pub duration: String,
    pub notes: Vec<(String, String)>,
}

/// The page's overall status.
pub(crate) struct Overall {
    pub class: &'static str,
    pub label: &'static str,
    pub icon: &'static str,
}

#[derive(Template)]
#[template(path = "public_status.html")]
struct PublicPage {
    title: String,
    description: String,
    overall: Overall,
    monitors: Vec<PublicMonitor>,
    incidents: Vec<PublicIncident>,
    first_day: String,
    updated: String,
}

impl PublicPage {
    fn asset(&self, name: &str) -> String {
        assets::url(name)
    }
}

/// `GET /status/{slug}`.
pub(crate) async fn by_slug(
    State(state): State<WebState>,
    Path(slug): Path<String>,
) -> Result<Response, WebError> {
    let page = state.api().storage().status_page_by_slug(&slug).await?;
    render(&state, page).await
}

/// `GET /` on a custom hostname.
pub(crate) async fn by_hostname(state: &WebState, host: &str) -> Result<Response, WebError> {
    let page = state.api().storage().status_page_by_hostname(host).await?;
    render(&state.clone(), page).await
}

async fn render(state: &WebState, page: Option<StatusPage>) -> Result<Response, WebError> {
    let page = page
        .filter(|page| page.published)
        .ok_or_else(WebError::not_found)?;
    let mut response = html(&build(state, &page).await?)?;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(CACHE_CONTROL),
    );
    Ok(response)
}

async fn build(state: &WebState, page: &StatusPage) -> Result<PublicPage, WebError> {
    let storage = state.api().storage();
    let account = page.account;
    let now = state.api().now();
    let listed = storage.status_page_monitors(account, page.id).await?;
    let records = storage.monitors(account).await?;
    let states = states(storage.as_ref(), account).await?;

    let mut monitors = Vec::with_capacity(listed.len());
    let mut names: Vec<(MonitorId, String)> = Vec::with_capacity(listed.len());
    let mut statuses = Vec::with_capacity(listed.len());
    for entry in &listed {
        let Some(record) = records.iter().find(|r| r.monitor.id == entry.monitor) else {
            continue;
        };
        let name = entry
            .display_name
            .clone()
            .unwrap_or_else(|| record.monitor.name.clone());
        let status = status_of(record, states.get(&entry.monitor));
        let days = storage
            .daily_uptime(account, entry.monitor, DAYS, now)
            .await?;
        let total = days.iter().fold(Uptime::default(), |sum, day| Uptime {
            checks: sum.checks + day.uptime.checks,
            up: sum.up + day.uptime.up,
        });
        monitors.push(PublicMonitor {
            name: name.clone(),
            status: StatusView::of(status),
            uptime: format::uptime(total),
            bars: days.iter().map(bar).collect(),
        });
        names.push((entry.monitor, name));
        statuses.push(status);
    }

    let mut incidents = Vec::new();
    for (id, name) in &names {
        let recent = storage
            .monitor_incidents(account, *id, Page::first(MAX_INCIDENTS as u32))
            .await?;
        for record in recent {
            let incident = record.incident;
            let relevant = incident.is_open()
                || now
                    .duration_since(incident.started_at)
                    .is_some_and(|age| age <= RECENT);
            if !relevant {
                continue;
            }
            let notes = storage
                .incident_notes(account, record.id)
                .await?
                .into_iter()
                .map(|note| (format::time(note.at), note.body))
                .collect();
            incidents.push((
                incident.started_at,
                PublicIncident {
                    monitor: name.clone(),
                    cause: sentence(&incident.cause.to_string()),
                    open: incident.is_open(),
                    started: format::time(incident.started_at),
                    resolved: incident.resolved_at.map(format::time),
                    duration: format::duration(incident.duration(now)),
                    notes,
                },
            ));
        }
    }
    // Open incidents first, then newest first.
    incidents.sort_by_key(|(started, incident)| (!incident.open, std::cmp::Reverse(*started)));
    incidents.truncate(MAX_INCIDENTS);

    let first_day =
        Timestamp::from_unix_millis(now.as_unix_millis() - i64::from(DAYS - 1) * 86_400_000);
    Ok(PublicPage {
        title: page.title.clone(),
        description: page.description.clone(),
        overall: overall(&statuses),
        monitors,
        incidents: incidents
            .into_iter()
            .map(|(_, incident)| incident)
            .collect(),
        first_day: format::date(first_day),
        updated: format::time(now),
    })
}

/// A day's bar: its colour class and a description for its tooltip.
fn bar(day: &DayUptime) -> Bar {
    let class = match day.uptime.ratio() {
        None => "none",
        Some(ratio) if ratio >= 0.999 => "good",
        Some(ratio) if ratio >= 0.95 => "warn",
        Some(_) => "bad",
    };
    let title = match day.uptime.ratio() {
        None => format!("{}: no data", format::date(day.day)),
        Some(_) => format!(
            "{}: {} uptime",
            format::date(day.day),
            format::uptime(day.uptime)
        ),
    };
    Bar { class, title }
}

/// All up, some down, or all down; paused and pending monitors do not
/// count.
fn overall(statuses: &[Status]) -> Overall {
    let watched = statuses
        .iter()
        .filter(|status| matches!(status, Status::Up | Status::Down))
        .count();
    let down = statuses.iter().filter(|s| **s == Status::Down).count();
    match down {
        0 => Overall {
            class: "up",
            label: "All systems operational",
            icon: "▲",
        },
        down if down == watched => Overall {
            class: "down",
            label: "Major outage",
            icon: "▼",
        },
        _ => Overall {
            class: "partial",
            label: "Partial outage",
            icon: "▼",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overall_status() {
        assert_eq!(overall(&[]).class, "up");
        assert_eq!(overall(&[Status::Up, Status::Paused]).class, "up");
        assert_eq!(overall(&[Status::Up, Status::Down]).class, "partial");
        assert_eq!(overall(&[Status::Down, Status::Pending]).class, "down");
    }

    #[test]
    fn bars() {
        let day = |checks, up| DayUptime {
            day: Timestamp::EPOCH,
            uptime: Uptime { checks, up },
        };
        assert_eq!(bar(&day(0, 0)).class, "none");
        assert_eq!(bar(&day(1000, 1000)).class, "good");
        assert_eq!(bar(&day(1000, 990)).class, "warn");
        assert_eq!(bar(&day(10, 5)).class, "bad");
        assert_eq!(bar(&day(4, 4)).title, "1970-01-01: 100.00% uptime");
    }
}
