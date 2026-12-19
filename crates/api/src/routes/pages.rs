//! Status pages, their sections and the monitors they show.
//!
//! A page lists its monitors in named sections. A page made or replaced
//! with a flat `monitors` list gets a single section; one given `sections`
//! gets those. Either way the response carries both: `sections`, and
//! `monitors` flattened in display order, so clients written before
//! sections keep working.

use std::collections::HashSet;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use uptimefish_core::{MonitorId, Timestamp};
use uptimefish_storage::{
    BarWindow, MAX_NAME_BYTES, MAX_PAGE_MONITORS, MAX_PAGE_SECTIONS, PageLayout, PageLook, Role,
    SectionId, SectionInput, StatusPage, StatusPageId, StatusPageInput, StatusPageMonitor,
    StatusPageSection, Subscriber, SubscriberId, is_valid_slug,
};

use super::{List, Paging};
use crate::auth::{Admin, CurrentUser, RequireRole};
use crate::error::ApiError;
use crate::extract::{Json, Path, Query};
use crate::state::ApiState;

/// A monitor listed on a status page.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageMonitor {
    pub monitor: MonitorId,
    /// Shown instead of the monitor's own name.
    #[serde(default)]
    pub display_name: Option<String>,
}

/// A status page's settings and monitors, for create and update.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageInput {
    pub slug: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub published: bool,
    /// A blank hostname is none.
    #[serde(default)]
    pub custom_hostname: Option<String>,
    /// In display order, as one section. Leave empty when giving
    /// `sections`.
    #[serde(default)]
    pub monitors: Vec<PageMonitor>,
    /// Named sections in display order, instead of `monitors`.
    #[serde(default)]
    pub sections: Option<Vec<PageSection>>,
    /// Which uptime bars the page shows: `24h` (hourly) or `90d` (daily).
    /// New pages default to `24h`; an update without it keeps the setting.
    #[serde(default)]
    pub bar_window: Option<BarWindow>,
    /// The page's look, `plain` or `fish`. New pages default to `plain`;
    /// an update without it keeps the setting.
    #[serde(default)]
    pub look: Option<PageLook>,
    /// Whether visitors may subscribe to email updates. New pages default
    /// to off; an update without it keeps the setting.
    #[serde(default)]
    pub subscriptions_enabled: Option<bool>,
    /// Whether the page shows the account's theme pack (`/theme`), which
    /// applies to the `fish` look only. New pages default to off; an
    /// update without it keeps the setting.
    #[serde(default)]
    pub use_theme: Option<bool>,
}

/// A named group of monitors on a status page.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageSection {
    /// May be blank, for a section shown without a heading.
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub monitors: Vec<PageMonitor>,
}

#[derive(Debug, Serialize)]
struct PageView {
    id: StatusPageId,
    slug: String,
    title: String,
    description: String,
    published: bool,
    custom_hostname: Option<String>,
    bar_window: BarWindow,
    look: PageLook,
    subscriptions_enabled: bool,
    /// Subscriptions are on and the server can send email.
    subscriptions_available: bool,
    use_theme: bool,
    created_at: Timestamp,
    updated_at: Timestamp,
    sections: Vec<SectionView>,
    monitors: Vec<PageMonitor>,
}

#[derive(Debug, Serialize)]
struct SectionView {
    id: SectionId,
    name: String,
    monitors: Vec<PageMonitor>,
}

fn page_monitor(m: StatusPageMonitor) -> PageMonitor {
    PageMonitor {
        monitor: m.monitor,
        display_name: m.display_name,
    }
}

impl PageView {
    fn new(page: StatusPage, sections: Vec<StatusPageSection>, email: bool) -> Self {
        let monitors = sections
            .iter()
            .flat_map(|s| s.monitors.iter().cloned().map(page_monitor))
            .collect();
        Self {
            id: page.id,
            slug: page.slug,
            title: page.title,
            description: page.description,
            published: page.published,
            custom_hostname: page.custom_hostname,
            bar_window: page.bar_window,
            look: page.look,
            subscriptions_enabled: page.subscriptions_enabled,
            subscriptions_available: page.subscriptions_enabled && email,
            use_theme: page.use_theme,
            created_at: page.created_at,
            updated_at: page.updated_at,
            sections: sections
                .into_iter()
                .map(|s| SectionView {
                    id: s.id,
                    name: s.name,
                    monitors: s.monitors.into_iter().map(page_monitor).collect(),
                })
                .collect(),
            monitors,
        }
    }
}

fn stored(monitors: Vec<PageMonitor>) -> Vec<StatusPageMonitor> {
    monitors
        .into_iter()
        .map(|m| StatusPageMonitor {
            monitor: m.monitor,
            display_name: m.display_name.map(|name| name.trim().to_owned()),
        })
        .collect()
}

/// Checks the input and returns it in storage's form. Every monitor must
/// be the caller's and appear once, so storing them cannot fail halfway.
/// Settings the input leaves out (`bar_window`, `look`,
/// `subscriptions_enabled`, `use_theme`) are left to the write itself: the defaults for
/// a new page, and on an update whatever the stored page has when the write
/// happens, so leaving them out never undoes a concurrent change.
async fn checked(
    state: &ApiState,
    current: &CurrentUser,
    input: PageInput,
) -> Result<(StatusPageInput, PageLayout), ApiError> {
    check_shape(state, &input)?;
    let listed: Vec<&PageMonitor> = match &input.sections {
        Some(sections) => sections.iter().flat_map(|s| &s.monitors).collect(),
        None => input.monitors.iter().collect(),
    };
    let owned: HashSet<MonitorId> = state
        .storage()
        .monitors(current.account())
        .await?
        .into_iter()
        .map(|record| record.monitor.id)
        .collect();
    let mut seen = HashSet::new();
    for entry in listed {
        if !owned.contains(&entry.monitor) {
            return Err(ApiError::invalid(format!(
                "monitor {} does not exist",
                entry.monitor
            )));
        }
        if !seen.insert(entry.monitor) {
            return Err(ApiError::invalid(format!(
                "monitor {} is listed twice",
                entry.monitor
            )));
        }
    }
    let page = StatusPageInput {
        slug: input.slug,
        title: input.title.trim().to_owned(),
        description: input.description,
        published: input.published,
        custom_hostname: input.custom_hostname.filter(|host| !host.trim().is_empty()),
        bar_window: input.bar_window,
        look: input.look,
        subscriptions_enabled: input.subscriptions_enabled,
        use_theme: input.use_theme,
    };
    let layout = match input.sections {
        Some(sections) => PageLayout::Sections(
            sections
                .into_iter()
                .map(|s| SectionInput {
                    name: s.name.trim().to_owned(),
                    monitors: stored(s.monitors),
                })
                .collect(),
        ),
        None => PageLayout::Monitors(stored(input.monitors)),
    };
    // Before anything is stored, so a new page is never made with a layout
    // that cannot be.
    layout.check()?;
    Ok((page, layout))
}

/// The checks on a page's input that need no stored data: an import's dry
/// run makes them too, to predict what the import would refuse.
pub(crate) fn check_shape(state: &ApiState, input: &PageInput) -> Result<(), ApiError> {
    if !is_valid_slug(&input.slug) {
        return Err(ApiError::invalid(
            "the slug must be 1-63 lowercase letters, digits or inner hyphens",
        ));
    }
    // Requests for the service's own hostname go to the dashboard, so a
    // page there could never be shown.
    if let Some(host) = input.custom_hostname.as_deref()
        && is_own_hostname(&state.config().base_url, host)
    {
        return Err(ApiError::invalid(
            "the custom hostname is this service's own hostname",
        ));
    }
    if input.sections.is_some() && !input.monitors.is_empty() {
        return Err(ApiError::invalid(
            "give either monitors or sections, not both",
        ));
    }
    if let Some(sections) = &input.sections
        && sections.len() > MAX_PAGE_SECTIONS
    {
        return Err(ApiError::invalid("a status page has at most 50 sections"));
    }
    // Checked here, not only by storage, because the page's settings are
    // stored before its layout.
    if let Some(sections) = &input.sections
        && sections
            .iter()
            .any(|s| s.name.trim().len() > MAX_NAME_BYTES)
    {
        return Err(ApiError::invalid("a section name is too long"));
    }
    let listed: Vec<&PageMonitor> = match &input.sections {
        Some(sections) => sections.iter().flat_map(|s| &s.monitors).collect(),
        None => input.monitors.iter().collect(),
    };
    if listed.len() > MAX_PAGE_MONITORS {
        return Err(ApiError::invalid(
            "a status page shows at most 500 monitors",
        ));
    }
    for entry in listed {
        if entry
            .display_name
            .as_deref()
            .is_some_and(|name| name.trim().is_empty() || name.trim().len() > MAX_NAME_BYTES)
        {
            return Err(ApiError::invalid(format!(
                "the display name of monitor {} is empty or too long",
                entry.monitor
            )));
        }
    }
    Ok(())
}

async fn store_layout(
    state: &ApiState,
    current: &CurrentUser,
    page: StatusPageId,
    layout: &PageLayout,
) -> Result<(), ApiError> {
    let storage = state.storage();
    match layout {
        PageLayout::Monitors(monitors) => {
            storage
                .set_status_page_monitors(current.account(), page, monitors)
                .await?;
        }
        PageLayout::Sections(sections) => {
            storage
                .set_status_page_sections(current.account(), page, sections)
                .await?;
        }
    }
    Ok(())
}

async fn view(
    state: &ApiState,
    current: &CurrentUser,
    page: StatusPage,
) -> Result<PageView, ApiError> {
    let sections = state
        .storage()
        .status_page_sections(current.account(), page.id)
        .await?;
    let email = state.dispatcher().email_configured();
    Ok(PageView::new(page, sections, email))
}

/// `GET /status-pages`.
pub(super) async fn list(
    State(state): State<ApiState>,
    current: CurrentUser,
) -> Result<Response, ApiError> {
    let pages = state.storage().status_pages(current.account()).await?;
    let mut views = Vec::with_capacity(pages.len());
    for page in pages {
        views.push(view(&state, &current, page).await?);
    }
    Ok(List::all(views).into_response())
}

/// `GET /status-pages/{id}`.
pub(super) async fn get(
    State(state): State<ApiState>,
    current: CurrentUser,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    let page = state
        .storage()
        .status_page(current.account(), StatusPageId(id))
        .await?;
    Ok(axum::Json(view(&state, &current, page).await?).into_response())
}

/// `POST /status-pages`.
pub(super) async fn create(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Json(input): Json<PageInput>,
) -> Result<Response, ApiError> {
    let page = create_status_page(&state, &current, input).await?;
    let view = view(&state, &current, page).await?;
    Ok((StatusCode::CREATED, axum::Json(view)).into_response())
}

/// Creates a status page and its sections for an owner or admin. Every
/// monitor must be the caller's and appear once.
pub async fn create_status_page(
    state: &ApiState,
    current: &CurrentUser,
    input: PageInput,
) -> Result<StatusPage, ApiError> {
    current.require(Role::Admin)?;
    let account = current.account();
    let (input, layout) = checked(state, current, input).await?;
    let page = state
        .storage()
        .create_status_page(account, &input, state.now())
        .await?;
    if let Err(error) = store_layout(state, current, page.id, &layout).await {
        // A monitor was deleted meanwhile: do not leave a half-made page.
        state.storage().delete_status_page(account, page.id).await?;
        return Err(error);
    }
    Ok(page)
}

/// `PUT /status-pages/{id}`: replaces the page and its monitors.
pub(super) async fn update(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
    Json(input): Json<PageInput>,
) -> Result<Response, ApiError> {
    let page = update_status_page(&state, &current, StatusPageId(id), input).await?;
    Ok(axum::Json(view(&state, &current, page).await?).into_response())
}

/// Replaces a status page and its sections for an owner or admin.
/// Settings the input leaves out (`bar_window`, `subscriptions_enabled`)
/// are kept.
pub async fn update_status_page(
    state: &ApiState,
    current: &CurrentUser,
    id: StatusPageId,
    input: PageInput,
) -> Result<StatusPage, ApiError> {
    current.require(Role::Admin)?;
    let account = current.account();
    // 404 before 422 for another account's page.
    state.storage().status_page(account, id).await?;
    let (input, layout) = checked(state, current, input).await?;
    // Together, so a rejected layout cannot leave new settings, such as
    // `published`, behind.
    let page = state
        .storage()
        .replace_status_page(account, id, &input, &layout, state.now())
        .await?;
    Ok(page)
}

/// A status page's subscriber, as its admins see it.
#[derive(Debug, Serialize)]
struct SubscriberView {
    id: SubscriberId,
    email: String,
    /// Whether they followed the confirmation link; only confirmed
    /// subscribers get email.
    confirmed: bool,
    created_at: Timestamp,
    confirmed_at: Option<Timestamp>,
}

impl From<Subscriber> for SubscriberView {
    fn from(s: Subscriber) -> Self {
        Self {
            id: s.id,
            confirmed: s.is_confirmed(),
            email: s.email,
            created_at: s.created_at,
            confirmed_at: s.confirmed_at,
        }
    }
}

/// `GET /status-pages/{id}/subscribers`, newest first, paged.
pub(super) async fn subscribers(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
    Query(paging): Query<Paging>,
) -> Result<Response, ApiError> {
    let page = paging.page()?;
    let items = state
        .storage()
        .page_subscribers(current.account(), StatusPageId(id), page)
        .await?;
    Ok(List::paged(items.into_iter().map(SubscriberView::from).collect(), page).into_response())
}

/// `DELETE /status-pages/{id}/subscribers/{subscriber}`.
pub(super) async fn remove_subscriber(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path((id, subscriber)): Path<(u64, u64)>,
) -> Result<Response, ApiError> {
    state
        .storage()
        .remove_page_subscriber(
            current.account(),
            StatusPageId(id),
            SubscriberId(subscriber),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `DELETE /status-pages/{id}`.
pub(super) async fn delete(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    state
        .storage()
        .delete_status_page(current.account(), StatusPageId(id))
        .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Whether `host` names the service itself, ignoring case, outer spaces and
/// trailing dots on either side.
fn is_own_hostname(base_url: &url::Url, host: &str) -> bool {
    base_url.host_str().is_some_and(|own| {
        host.trim()
            .trim_end_matches('.')
            .eq_ignore_ascii_case(own.trim_end_matches('.'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_hostname_ignores_case_and_trailing_dots() {
        for base in ["https://uptime.example/", "https://uptime.example./"] {
            let base = url::Url::parse(base).unwrap();
            for host in ["uptime.example", "Uptime.Example.", " uptime.example "] {
                assert!(is_own_hostname(&base, host), "{base} {host:?}");
            }
            assert!(!is_own_hostname(&base, "status.uptime.example"), "{base}");
        }
    }
}
