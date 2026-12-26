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

use std::collections::HashMap;
use std::time::Duration;

use askama::Template;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use uptimefish_api::actions::{self, OverallStatus, PublicBar, PublicStatus, WindowState};
use uptimefish_core::{MonitorId, Timestamp};
use uptimefish_storage::{BarWindow, IncidentRecord, StatusPage, Uptime};

use super::StatusView;
use crate::assets;
use crate::error::{WebError, headline};
use crate::format::{self, Day, Span, Stamp};
use crate::gzip;
use crate::page_cache::{Rendered, Source};
use crate::state::WebState;
use crate::strip::{Square, square};
use crate::theme_pack;

/// Status pages may be cached briefly, by browsers and shared caches.
pub(crate) const CACHE_CONTROL: &str = "public, max-age=30";
/// How far back resolved incidents are listed.
const RECENT_MS: i64 = 14 * 86_400_000;
/// Most incidents listed.
const MAX_INCIDENTS: u32 = 20;
/// Resolved incidents shown before the rest are folded away.
const PAST_SHOWN: usize = 5;
const HOUR_MS: i64 = 3_600_000;

/// One monitor's row.
pub(crate) struct PublicMonitor {
    pub name: String,
    pub status: StatusView,
    /// Uptime over the squares' window: `98.7%`.
    pub uptime: String,
    /// How long it was up in the window, `23h 42m up`, when a check failed;
    /// next to 100% it would only repeat the window's length.
    pub up_for: Option<String>,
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
    /// How many are in maintenance, which visitors must not read as down.
    pub maintenance: usize,
}

pub(crate) struct PublicIncident {
    pub monitor: String,
    pub cause: String,
    pub open: bool,
    pub started: Stamp,
    pub duration: String,
    /// Newest first.
    pub notes: Vec<(Stamp, String)>,
}

/// A maintenance window that affects the page, in progress or planned.
pub(crate) struct PublicMaintenance {
    pub title: String,
    pub description: String,
    pub active: bool,
    pub span: Span,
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
    /// How much of the page is down: `2 of 9 services are down`.
    pub detail: Option<String>,
}

#[derive(Template)]
#[template(path = "public_status.html")]
struct PublicPage {
    /// The account's theme stylesheet, when the page uses it.
    theme_css: Option<String>,
    title: String,
    description: String,
    overall: Overall,
    sections: Vec<Section>,
    /// `24` hourly or `90` daily squares.
    squares: usize,
    axis_start: &'static str,
    open: Vec<PublicIncident>,
    /// Resolved incidents, by the day they began.
    past: Vec<Day<PublicIncident>>,
    /// Those folded away, and how many there are.
    older: Vec<Day<PublicIncident>>,
    older_count: usize,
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

    /// What the uptime figures and squares cover.
    fn window(&self) -> &'static str {
        if self.squares == 24 {
            "24 hours"
        } else {
            "90 days"
        }
    }

    /// What one square stands for.
    fn square_unit(&self) -> &'static str {
        if self.squares == 24 { "hour" } else { "day" }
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
    headers: HeaderMap,
) -> Result<Response, WebError> {
    let page = state.api().storage().status_page_by_slug(&slug).await?;
    render(&state, page, false, &headers).await
}

/// `GET /` on a custom hostname.
pub(crate) async fn by_hostname(
    state: &WebState,
    host: &str,
    headers: &HeaderMap,
) -> Result<Response, WebError> {
    let page = state.api().storage().status_page_by_hostname(host).await?;
    render(state, page, true, headers).await
}

/// Answers with a published page. `at_root` is whether it is served at its
/// custom hostname's root rather than at `/status/{slug}`.
///
/// The body is shared between visitors, so nothing in it may come from the
/// request.
async fn render(
    state: &WebState,
    page: Option<StatusPage>,
    at_root: bool,
    headers: &HeaderMap,
) -> Result<Response, WebError> {
    let page = page
        .filter(|page| page.published)
        .ok_or_else(WebError::not_found)?;
    let theme_css = if page.use_theme {
        theme_pack::link(state, page.account).await
    } else {
        None
    };
    let source = Source { page, theme_css };
    let body = state
        .pages()
        .get_or_build(&source, at_root, async {
            let base = if at_root {
                String::new()
            } else {
                format!("/status/{}", source.page.slug)
            };
            Ok(Rendered::new(build(state, &source, &base).await?.render()?))
        })
        .await?;
    let common = [
        (
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        ),
        (
            header::CACHE_CONTROL,
            HeaderValue::from_static(CACHE_CONTROL),
        ),
        (header::VARY, HeaderValue::from_static("accept-encoding")),
    ];
    if gzip::accepted(headers) {
        let encoding = [(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"))];
        return Ok((common, encoding, body.gzip).into_response());
    }
    Ok((common, body.html).into_response())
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

async fn build(state: &WebState, source: &Source, base: &str) -> Result<PublicPage, WebError> {
    let page = &source.page;
    let storage = state.api().storage();
    let account = page.account;
    let now = state.api().now();
    let view = actions::public_page(state.api(), page).await?;
    let by_hour = view.bar_window == BarWindow::Hours24;

    let sections: Vec<Section> = view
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
                    up_for: (monitor.uptime.up < monitor.uptime.checks)
                        .then(|| up_for(monitor.time_up_ms, monitor.observed_ms)),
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
                maintenance: monitors
                    .iter()
                    .filter(|m| m.status.class == "maint")
                    .count(),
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
            span: Span {
                from: window.starts_at,
                to: window.ends_at,
            },
            monitors: window.monitors.join(", "),
        })
        .collect();

    // Incidents of the listed monitors, under their display names.
    let names: HashMap<MonitorId, &str> = view
        .sections
        .iter()
        .flat_map(|section| &section.monitors)
        .map(|monitor| (monitor.id, monitor.name.as_str()))
        .collect();
    let listed: Vec<MonitorId> = names.keys().copied().collect();
    let since = Timestamp::from_unix_millis(now.as_unix_millis().saturating_sub(RECENT_MS));
    let (open, mut past): (Vec<_>, Vec<PublicIncident>) = storage
        .recent_incidents(account, &listed, since, MAX_INCIDENTS)
        .await?
        .into_iter()
        .map(|(IncidentRecord { incident, .. }, notes)| PublicIncident {
            monitor: names
                .get(&incident.monitor)
                .copied()
                .unwrap_or_default()
                .to_owned(),
            cause: headline(&incident.cause.to_string()),
            open: incident.is_open(),
            started: Stamp(incident.started_at),
            duration: format::duration(incident.duration(now)),
            notes: notes
                .into_iter()
                .rev()
                .map(|note| (Stamp(note.at), note.body))
                .collect(),
        })
        .partition(|incident| incident.open);
    // One or two more are shown rather than put behind a click.
    let older = if past.len() > PAST_SHOWN + 2 {
        past.split_off(PAST_SHOWN)
    } else {
        Vec::new()
    };
    let older_count = older.len();
    let by_day =
        |incidents: Vec<PublicIncident>| format::by_day(incidents, |past| past.started.0, now);

    Ok(PublicPage {
        theme_css: source.theme_css.clone(),
        title: page.title.clone(),
        description: page.description.clone(),
        overall: Overall {
            detail: down_detail(
                sections.iter().map(|section| section.down).sum(),
                sections.iter().map(|section| section.monitors.len()).sum(),
            ),
            ..overall(view.status)
        },
        sections,
        squares: if by_hour { 24 } else { 90 },
        axis_start: if by_hour { "24h ago" } else { "90 days ago" },
        open,
        past: by_day(past),
        older: by_day(older),
        older_count,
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

/// `1 of 9 services is down`, or `None` with all of them up.
fn down_detail(down: usize, services: usize) -> Option<String> {
    match (down, services) {
        (0, _) => None,
        (1, 1) => Some("The service is down".to_owned()),
        (1, _) => Some(format!("1 of {services} services is down")),
        (down, _) if down == services => Some(format!("All {services} services are down")),
        _ => Some(format!("{down} of {services} services are down")),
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
    Overall {
        class,
        label,
        icon,
        detail: None,
    }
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
    fn the_banner_counts_what_is_down() {
        assert_eq!(down_detail(0, 9), None);
        assert_eq!(down_detail(1, 1).unwrap(), "The service is down");
        assert_eq!(down_detail(1, 9).unwrap(), "1 of 9 services is down");
        assert_eq!(down_detail(2, 9).unwrap(), "2 of 9 services are down");
        assert_eq!(down_detail(9, 9).unwrap(), "All 9 services are down");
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
