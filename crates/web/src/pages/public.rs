//! Public status pages.
//!
//! The page itself — sections, each monitor's status, uptime and bars,
//! maintenance and the overall status — is the API's
//! [`public_page`](actions::public_page), the same view
//! `GET /api/v1/public/status-pages/{slug}` returns, so the two never
//! disagree. It reads only the page's own account and the monitors it
//! lists, and shows each under its display name and nothing else: no URL,
//! host, check type or setting. Incidents are added here, the same way.
//!
//! Pages are cached by shared caches, so nothing here depends on the
//! request's cookies: the theme is applied by `theme-init.js`.

use std::time::Duration;

use askama::Template;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, header};
use axum::response::Response;
use uptimefish_api::actions::{self, OverallStatus, PublicBar, PublicStatus, WindowState};
use uptimefish_core::{MonitorId, Timestamp};
use uptimefish_storage::{BarWindow, Page, PageLook, StatusPage, Uptime};

use super::{StatusView, html};
use crate::assets;
use crate::error::{WebError, sentence};
use crate::format;
use crate::state::WebState;
use crate::strip::{Square, square};
use crate::theme_pack;

/// Status pages may be cached briefly, by browsers and shared caches.
pub(crate) const CACHE_CONTROL: &str = "public, max-age=30";
/// How far back resolved incidents are listed.
const RECENT: Duration = Duration::from_secs(14 * 86_400);
/// Most incidents listed.
const MAX_INCIDENTS: usize = 20;
const HOUR_MS: i64 = 3_600_000;

/// One monitor's row.
pub(crate) struct PublicMonitor {
    pub name: String,
    pub status: StatusView,
    /// Uptime over the squares' window: `98.7%`.
    pub uptime: String,
    /// How long it was up in the window: `23h 42m up`.
    pub up_for: String,
    pub squares: Vec<Square>,
}

/// A titled group of monitors. An empty name shows no heading.
pub(crate) struct Section {
    pub name: String,
    pub monitors: Vec<PublicMonitor>,
    /// How many are up.
    pub up: usize,
    /// How many are down, shown before the up count.
    pub down: usize,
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

/// A maintenance window that affects the page, in progress or planned.
pub(crate) struct PublicMaintenance {
    pub title: String,
    pub description: String,
    pub active: bool,
    pub starts: String,
    pub ends: String,
    /// The page's monitors it covers, by display name.
    pub monitors: String,
}

/// The page's overall status.
pub(crate) struct Overall {
    /// `up`, `partial`, `down`, `maint` or `pending`.
    pub class: &'static str,
    pub label: &'static str,
    /// The banner's icon.
    pub icon: &'static str,
}

#[derive(Template)]
#[template(path = "public_status.html")]
struct PublicPage {
    /// The owner's choice, `plain` or `fish`; never the visitor's.
    look: &'static str,
    /// The account's theme stylesheet, when the page uses it and has the
    /// fish look, which packs apply to.
    theme_css: Option<String>,
    title: String,
    description: String,
    overall: Overall,
    sections: Vec<Section>,
    /// `24` hourly or `90` daily squares.
    squares: usize,
    axis_start: &'static str,
    open: Vec<PublicIncident>,
    past: Vec<PublicIncident>,
    maintenance: Vec<PublicMaintenance>,
    /// Where the email sign-up form posts, when subscriptions are on and
    /// the server can send email.
    subscribe: Option<String>,
    updated_iso: String,
    updated: String,
}

impl PublicPage {
    fn asset(&self, name: &str) -> String {
        assets::url(name)
    }

    /// The page's favicon, and in plain its mark: the fish badge, or the
    /// plain look's pixel fish. The fish look's page shows no mark.
    fn mark(&self) -> String {
        assets::url(if self.look == "fish" {
            "favicon.svg"
        } else {
            "favicon-plain.svg"
        })
    }

    fn has_active_maintenance(&self) -> bool {
        self.maintenance.iter().any(|window| window.active)
    }

    fn has_planned_maintenance(&self) -> bool {
        self.maintenance.iter().any(|window| !window.active)
    }
}

/// `GET /status/{slug}`.
pub(crate) async fn by_slug(
    State(state): State<WebState>,
    Path(slug): Path<String>,
) -> Result<Response, WebError> {
    let page = state.api().storage().status_page_by_slug(&slug).await?;
    render(&state, page, &format!("/status/{slug}")).await
}

/// `GET /` on a custom hostname.
pub(crate) async fn by_hostname(state: &WebState, host: &str) -> Result<Response, WebError> {
    let page = state.api().storage().status_page_by_hostname(host).await?;
    render(state, page, "").await
}

/// Renders a published page. `base` is the page's path: `/status/{slug}`,
/// or empty at a custom hostname's root.
async fn render(
    state: &WebState,
    page: Option<StatusPage>,
    base: &str,
) -> Result<Response, WebError> {
    let page = page
        .filter(|page| page.published)
        .ok_or_else(WebError::not_found)?;
    let mut response = html(&build(state, &page, base).await?)?;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(CACHE_CONTROL),
    );
    Ok(response)
}

fn status_view(status: PublicStatus) -> StatusView {
    use uptimefish_core::Status;
    match status {
        PublicStatus::Up => StatusView::of(Status::Up),
        PublicStatus::Down => StatusView::of(Status::Down),
        PublicStatus::Pending => StatusView::of(Status::Pending),
        PublicStatus::Paused => StatusView::of(Status::Paused),
        PublicStatus::Maintenance => StatusView::MAINTENANCE,
    }
}

/// A bar as a square, labelled with its hour or day.
fn bar_square(bar: &PublicBar, by_hour: bool, now: Timestamp) -> Square {
    let period = if by_hour {
        let hour = bar.start.as_unix_millis().div_euclid(HOUR_MS);
        let current = now.as_unix_millis().div_euclid(HOUR_MS);
        let end = Timestamp::from_unix_millis((hour + 1) * HOUR_MS);
        format!(
            "{}–{} UTC",
            format::clock(bar.start),
            if hour == current {
                "now".to_owned()
            } else {
                format::clock(end)
            }
        )
    } else {
        format::date(bar.start)
    };
    let uptime = Uptime {
        checks: bar.uptime.checks,
        up: bar.uptime.up,
    };
    square(&period, uptime, bar.maintenance_checks)
}

async fn build(state: &WebState, page: &StatusPage, base: &str) -> Result<PublicPage, WebError> {
    let storage = state.api().storage();
    let account = page.account;
    let now = state.api().now();
    let view = actions::public_page(state.api(), page).await?;
    let by_hour = view.bar_window == BarWindow::Hours24;

    let sections = view
        .sections
        .iter()
        .filter(|section| !section.monitors.is_empty())
        .map(|section| {
            let monitors: Vec<PublicMonitor> = section
                .monitors
                .iter()
                .map(|monitor| PublicMonitor {
                    name: monitor.name.clone(),
                    status: status_view(monitor.status),
                    uptime: monitor
                        .uptime
                        .ratio
                        .map_or_else(|| "–".to_owned(), |ratio| format::short_percent(ratio, 1)),
                    up_for: up_for(monitor.time_up_ms, monitor.observed_ms),
                    squares: monitor
                        .bars
                        .iter()
                        .map(|bar| bar_square(bar, by_hour, now))
                        .collect(),
                })
                .collect();
            Section {
                name: section.name.clone(),
                up: monitors.iter().filter(|m| m.status.class == "up").count(),
                down: monitors.iter().filter(|m| m.status.class == "down").count(),
                monitors,
            }
        })
        .collect();
    let maintenance = view
        .maintenance
        .iter()
        .map(|window| PublicMaintenance {
            title: window.title.clone(),
            description: window.description.clone(),
            active: window.state == WindowState::Active,
            starts: format::time(window.starts_at),
            ends: format::time(window.ends_at),
            monitors: window.monitors.join(", "),
        })
        .collect();

    // Incidents of the listed monitors, under their display names.
    let records = storage.monitors(account).await?;
    let names: Vec<(MonitorId, String)> = storage
        .status_page_sections(account, page.id)
        .await?
        .into_iter()
        .flat_map(|section| section.monitors)
        .filter_map(|entry| {
            let record = records.iter().find(|r| r.monitor.id == entry.monitor)?;
            Some((
                entry.monitor,
                entry
                    .display_name
                    .unwrap_or_else(|| record.monitor.name.clone()),
            ))
        })
        .collect();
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
    let (open, past): (Vec<_>, Vec<_>) = incidents
        .into_iter()
        .map(|(_, incident)| incident)
        .partition(|incident| incident.open);

    let theme_css = if page.use_theme && page.look == PageLook::Fish {
        theme_pack::link(state, page.account).await
    } else {
        None
    };
    Ok(PublicPage {
        look: page.look.as_str(),
        theme_css,
        title: page.title.clone(),
        description: page.description.clone(),
        overall: overall(view.status),
        sections,
        squares: if by_hour { 24 } else { 90 },
        axis_start: if by_hour { "24h ago" } else { "90 days ago" },
        open,
        past,
        maintenance,
        subscribe: view
            .subscriptions_available
            .then(|| format!("{base}/subscribe")),
        updated_iso: format::iso(now),
        updated: format::ago_words(now, now),
    })
}

/// How long a monitor was up in the window, from the API's estimate:
/// `24h up`, `23h 42m up`, `89d 4h up`, or `no data`.
fn up_for(time_up_ms: u64, observed_ms: u64) -> String {
    if observed_ms == 0 {
        return "no data".to_owned();
    }
    let secs = time_up_ms / 1000;
    if secs >= 2 * 86_400 {
        return format!("{} up", format::duration(Duration::from_secs(secs)));
    }
    // Hours up to 48 and whole minutes: 24h, 23h 42m.
    match (secs / 3_600, secs % 3_600 / 60) {
        (hours, 0) => format!("{hours}h up"),
        (0, minutes) => format!("{minutes}m up"),
        (hours, minutes) => format!("{hours}h {minutes}m up"),
    }
}

/// The banner for the page's overall status.
fn overall(status: OverallStatus) -> Overall {
    let (class, label, icon) = match status {
        OverallStatus::Operational => ("up", "All systems operational", "check"),
        OverallStatus::PartialOutage => ("partial", "Partial outage", "alert"),
        OverallStatus::MajorOutage => ("down", "Major outage", "x"),
        OverallStatus::Maintenance => ("maint", "Maintenance in progress", "wrench"),
        OverallStatus::Unknown => ("pending", "Checking services", "clock"),
    };
    Overall { class, label, icon }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overall_banners_say_it_in_words() {
        assert_eq!(overall(OverallStatus::Operational).class, "up");
        assert_eq!(overall(OverallStatus::Maintenance).icon, "wrench");
        assert_eq!(overall(OverallStatus::Unknown).label, "Checking services");
    }

    #[test]
    fn up_time_in_words() {
        let hour = 3_600_000;
        assert_eq!(up_for(0, 0), "no data");
        assert_eq!(up_for(24 * hour, 24 * hour), "24h up");
        assert_eq!(
            up_for(23 * hour + 41 * 60_000 + 59_999, 24 * hour),
            "23h 41m up"
        );
        assert_eq!(up_for(30 * 60_000, hour), "30m up");
        assert_eq!(
            up_for(89 * 24 * hour + 4 * hour, 90 * 24 * hour),
            "89d 4h up"
        );
    }
}
