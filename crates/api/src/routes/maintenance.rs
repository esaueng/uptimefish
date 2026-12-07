//! Maintenance windows.
//!
//! A window is a planned, one-off period during which some monitors are
//! expected to fail. The engine keeps checking them but records those
//! checks as maintenance: they never alert, never open an incident and do
//! not count against uptime. See
//! [`uptimeworker_storage::maintenance`] for the details. Anyone in the
//! account may read windows; owners and admins change them. Every change
//! is passed on to the engine at once with
//! [`MonitorEvents::maintenance_changed`](crate::MonitorEvents::maintenance_changed).

use std::collections::HashSet;
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use uptimeworker_core::{MonitorId, Timestamp};
use uptimeworker_storage::{
    MaintenanceFilter, MaintenanceId, MaintenanceInput, MaintenanceWindow, Role,
};

use super::{List, Paging};
use crate::auth::{Admin, CurrentUser, RequireRole};
use crate::error::ApiError;
use crate::extract::{Json, Path, Query};
use crate::state::ApiState;

/// The shortest window that can be scheduled or edited to. The engine
/// guarantees a start notice only for windows at least this long. Ending a
/// running window early through [`end_window`] may leave it shorter.
pub const MIN_WINDOW_LENGTH: Duration = Duration::from_secs(60);

/// A window's fields, for create and update. Times are Unix milliseconds.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowInput {
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub starts_at: Timestamp,
    pub ends_at: Timestamp,
    /// The monitors it covers; each must be the caller's.
    #[serde(default)]
    pub monitors: Vec<MonitorId>,
}

/// Where a window is relative to now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowState {
    Upcoming,
    Active,
    Past,
}

impl WindowState {
    pub fn of(window: &MaintenanceWindow, now: Timestamp) -> Self {
        if window.is_upcoming(now) {
            Self::Upcoming
        } else if window.is_active(now) {
            Self::Active
        } else {
            Self::Past
        }
    }
}

/// A window as the API shows it.
#[derive(Debug, Clone, Serialize)]
pub struct WindowView {
    pub id: MaintenanceId,
    pub title: String,
    pub description: String,
    pub starts_at: Timestamp,
    pub ends_at: Timestamp,
    pub state: WindowState,
    pub monitors: Vec<MonitorId>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl WindowView {
    pub fn new(window: MaintenanceWindow, now: Timestamp) -> Self {
        Self {
            state: WindowState::of(&window, now),
            id: window.id,
            title: window.title,
            description: window.description,
            starts_at: window.starts_at,
            ends_at: window.ends_at,
            monitors: window.monitors,
            created_at: window.created_at,
            updated_at: window.updated_at,
        }
    }
}

/// `?state=current|past|all&limit=&offset=`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListQuery {
    #[serde(default)]
    state: Option<ListState>,
    limit: Option<u32>,
    offset: Option<u64>,
}

/// Which windows to list.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ListState {
    /// Active and upcoming, soonest first.
    #[default]
    Current,
    /// Ended, latest first.
    Past,
    /// Every window, newest start first.
    All,
}

/// `GET /maintenance`.
pub(super) async fn list(
    State(state): State<ApiState>,
    current: CurrentUser,
    Query(query): Query<ListQuery>,
) -> Result<Response, ApiError> {
    let page = Paging {
        limit: query.limit,
        offset: query.offset,
    }
    .page()?;
    let now = state.now();
    let filter = match query.state.unwrap_or_default() {
        ListState::Current => MaintenanceFilter::Current(now),
        ListState::Past => MaintenanceFilter::Past(now),
        ListState::All => MaintenanceFilter::All,
    };
    let windows = state
        .storage()
        .maintenance_windows(current.account(), filter, page)
        .await?;
    let views = windows
        .into_iter()
        .map(|w| WindowView::new(w, now))
        .collect();
    Ok(List::paged(views, page).into_response())
}

/// `GET /maintenance/{id}`.
pub(super) async fn get(
    State(state): State<ApiState>,
    current: CurrentUser,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    let window = state
        .storage()
        .maintenance(current.account(), MaintenanceId(id))
        .await?;
    Ok(axum::Json(WindowView::new(window, state.now())).into_response())
}

/// `POST /maintenance`.
pub(super) async fn create(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Json(input): Json<WindowInput>,
) -> Result<Response, ApiError> {
    let window = create_window(&state, &current, input).await?;
    let view = WindowView::new(window, state.now());
    Ok((StatusCode::CREATED, axum::Json(view)).into_response())
}

/// `PUT /maintenance/{id}`: replaces the window.
pub(super) async fn update(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
    Json(input): Json<WindowInput>,
) -> Result<Response, ApiError> {
    let window = update_window(&state, &current, MaintenanceId(id), input).await?;
    Ok(axum::Json(WindowView::new(window, state.now())).into_response())
}

/// `POST /maintenance/{id}/end`: ends an active window now.
pub(super) async fn end(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    let window = end_window(&state, &current, MaintenanceId(id)).await?;
    Ok(axum::Json(WindowView::new(window, state.now())).into_response())
}

/// `DELETE /maintenance/{id}`.
pub(super) async fn delete(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    delete_window(&state, &current, MaintenanceId(id)).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Checks the input is at least [`MIN_WINDOW_LENGTH`] long (400
/// `window_too_short`) and its monitors are the caller's, and returns it in
/// storage's form. A window that ends before it starts is left to storage
/// (422 `invalid`).
async fn checked(
    state: &ApiState,
    current: &CurrentUser,
    input: WindowInput,
) -> Result<MaintenanceInput, ApiError> {
    let length = input
        .ends_at
        .as_unix_millis()
        .saturating_sub(input.starts_at.as_unix_millis());
    let min = i64::try_from(MIN_WINDOW_LENGTH.as_millis()).unwrap_or(i64::MAX);
    if length > 0 && length < min {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "window_too_short",
            "a maintenance window must last at least 1 minute",
        ));
    }
    if !input.monitors.is_empty() {
        let owned: HashSet<MonitorId> = state
            .storage()
            .monitors(current.account())
            .await?
            .into_iter()
            .map(|record| record.monitor.id)
            .collect();
        if let Some(missing) = input.monitors.iter().find(|m| !owned.contains(m)) {
            return Err(ApiError::invalid(format!(
                "monitor {missing} does not exist"
            )));
        }
    }
    Ok(MaintenanceInput {
        title: input.title.trim().to_owned(),
        description: input.description,
        starts_at: input.starts_at,
        ends_at: input.ends_at,
        monitors: input.monitors,
    })
}

/// Creates a window for an owner or admin and tells the engine.
pub async fn create_window(
    state: &ApiState,
    current: &CurrentUser,
    input: WindowInput,
) -> Result<MaintenanceWindow, ApiError> {
    current.require(Role::Admin)?;
    let input = checked(state, current, input).await?;
    let window = state
        .storage()
        .create_maintenance(current.account(), &input, state.now())
        .await?;
    state.events().maintenance_changed();
    Ok(window)
}

/// Replaces a window for an owner or admin and tells the engine.
pub async fn update_window(
    state: &ApiState,
    current: &CurrentUser,
    id: MaintenanceId,
    input: WindowInput,
) -> Result<MaintenanceWindow, ApiError> {
    current.require(Role::Admin)?;
    // 404 before 422 for another account's window.
    state.storage().maintenance(current.account(), id).await?;
    let input = checked(state, current, input).await?;
    let window = state
        .storage()
        .update_maintenance(current.account(), id, &input, state.now())
        .await?;
    state.events().maintenance_changed();
    Ok(window)
}

/// Ends an active window now, for an owner or admin. 422 if it is not
/// active.
pub async fn end_window(
    state: &ApiState,
    current: &CurrentUser,
    id: MaintenanceId,
) -> Result<MaintenanceWindow, ApiError> {
    current.require(Role::Admin)?;
    let account = current.account();
    let window = state.storage().maintenance(account, id).await?;
    let now = state.now();
    if !window.is_active(now) {
        return Err(ApiError::invalid("the maintenance window is not active"));
    }
    let input = MaintenanceInput {
        title: window.title,
        description: window.description,
        starts_at: window.starts_at,
        // Ends is exclusive and must come after the start.
        ends_at: now.max(Timestamp::from_unix_millis(
            window.starts_at.as_unix_millis().saturating_add(1),
        )),
        monitors: window.monitors,
    };
    let window = state
        .storage()
        .update_maintenance(account, id, &input, now)
        .await?;
    state.events().maintenance_changed();
    Ok(window)
}

/// Deletes a window for an owner or admin and tells the engine.
pub async fn delete_window(
    state: &ApiState,
    current: &CurrentUser,
    id: MaintenanceId,
) -> Result<(), ApiError> {
    current.require(Role::Admin)?;
    state
        .storage()
        .delete_maintenance(current.account(), id)
        .await?;
    state.events().maintenance_changed();
    Ok(())
}
