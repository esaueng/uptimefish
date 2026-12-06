//! Status pages and the monitors they show.

use std::collections::HashSet;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use uptimeworker_core::{MonitorId, Timestamp};
use uptimeworker_storage::{
    MAX_PAGE_MONITORS, Role, StatusPage, StatusPageId, StatusPageInput, StatusPageMonitor,
    is_valid_slug,
};

use super::List;
use crate::auth::{Admin, CurrentUser, RequireRole};
use crate::error::ApiError;
use crate::extract::{Json, Path};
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
    /// In display order.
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
    created_at: Timestamp,
    updated_at: Timestamp,
    monitors: Vec<PageMonitor>,
}

impl PageView {
    fn new(page: StatusPage, monitors: Vec<StatusPageMonitor>) -> Self {
        Self {
            id: page.id,
            slug: page.slug,
            title: page.title,
            description: page.description,
            published: page.published,
            custom_hostname: page.custom_hostname,
            created_at: page.created_at,
            updated_at: page.updated_at,
            monitors: monitors
                .into_iter()
                .map(|m| PageMonitor {
                    monitor: m.monitor,
                    display_name: m.display_name,
                })
                .collect(),
        }
    }
}

/// Checks the input and returns it in storage's form. Every monitor must
/// be the caller's and appear once, so storing them cannot fail halfway.
async fn checked(
    state: &ApiState,
    current: &CurrentUser,
    input: PageInput,
) -> Result<(StatusPageInput, Vec<StatusPageMonitor>), ApiError> {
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
    if input.monitors.len() > MAX_PAGE_MONITORS {
        return Err(ApiError::invalid(
            "a status page shows at most 500 monitors",
        ));
    }
    let owned: HashSet<MonitorId> = state
        .storage()
        .monitors(current.account())
        .await?
        .into_iter()
        .map(|record| record.monitor.id)
        .collect();
    let mut seen = HashSet::new();
    for entry in &input.monitors {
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
    };
    let monitors = input
        .monitors
        .into_iter()
        .map(|m| StatusPageMonitor {
            monitor: m.monitor,
            display_name: m.display_name.map(|name| name.trim().to_owned()),
        })
        .collect();
    Ok((page, monitors))
}

async fn view(
    state: &ApiState,
    current: &CurrentUser,
    page: StatusPage,
) -> Result<PageView, ApiError> {
    let monitors = state
        .storage()
        .status_page_monitors(current.account(), page.id)
        .await?;
    Ok(PageView::new(page, monitors))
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

/// Creates a status page and its monitor list for an owner or admin. Every
/// monitor must be the caller's and appear once.
pub async fn create_status_page(
    state: &ApiState,
    current: &CurrentUser,
    input: PageInput,
) -> Result<StatusPage, ApiError> {
    current.require(Role::Admin)?;
    let account = current.account();
    let (input, monitors) = checked(state, current, input).await?;
    let page = state
        .storage()
        .create_status_page(account, &input, state.now())
        .await?;
    if let Err(error) = state
        .storage()
        .set_status_page_monitors(account, page.id, &monitors)
        .await
    {
        // A monitor was deleted meanwhile: do not leave a half-made page.
        state.storage().delete_status_page(account, page.id).await?;
        return Err(error.into());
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

/// Replaces a status page and its monitor list for an owner or admin.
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
    let (input, monitors) = checked(state, current, input).await?;
    let page = state
        .storage()
        .update_status_page(account, id, &input, state.now())
        .await?;
    state
        .storage()
        .set_status_page_monitors(account, id, &monitors)
        .await?;
    Ok(page)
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
