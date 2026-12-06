//! Monitors: create, read, update, delete, pause, resume and heartbeat
//! ping tokens.
//!
//! Every change is validated by [`Monitor::validate`], checked against the
//! deployment's [`Limits`](uptimeworker_core::Limits), written to storage and
//! then reported to [`MonitorEvents`](crate::MonitorEvents).
//!
//! A heartbeat monitor gets a ping token when it is created, or when another
//! monitor becomes one. The token is returned once, with its ping URL; storage
//! keeps only its hash, and regenerating it replaces the old one.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use uptimeworker_core::time::millis;
use uptimeworker_core::{Check, Interval, Monitor, MonitorId, MonitorState, Timestamp};
use uptimeworker_storage::{MonitorRecord, Role, TokenHash};

use super::List;
use crate::auth::token::random_token;
use crate::auth::{Admin, CurrentUser, RequireRole};
use crate::error::ApiError;
use crate::extract::{Json, Path};
use crate::state::ApiState;

/// A monitor's settings in a request.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MonitorInput {
    name: String,
    check: Check,
    /// Seconds.
    interval: Interval,
    /// Milliseconds. Defaults to 10 seconds; ignored by heartbeat monitors.
    #[serde(default = "default_timeout", with = "millis")]
    timeout: Duration,
    #[serde(default = "default_threshold")]
    failure_threshold: NonZeroU32,
    /// Create: defaults to `false`. Update: defaults to the current value.
    paused: Option<bool>,
}

fn default_timeout() -> Duration {
    Duration::from_secs(10)
}

fn default_threshold() -> NonZeroU32 {
    NonZeroU32::MIN
}

impl MonitorInput {
    fn into_monitor(self, id: MonitorId, paused: bool) -> Monitor {
        Monitor {
            id,
            name: self.name.trim().to_owned(),
            check: self.check,
            interval: self.interval,
            timeout: self.timeout,
            failure_threshold: self.failure_threshold,
            paused: self.paused.unwrap_or(paused),
        }
    }
}

/// A monitor as the API shows it.
#[derive(Debug, Serialize)]
pub(crate) struct MonitorView {
    #[serde(flatten)]
    monitor: Monitor,
    created_at: Timestamp,
    updated_at: Timestamp,
    has_ping_token: bool,
    last_ping_at: Option<Timestamp>,
    /// The up/down state, once the engine has saved one.
    state: Option<MonitorState>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    ping: Option<PingSecret>,
}

/// A newly issued ping token and the URL to call with it. Shown once.
#[derive(Debug, Clone, Serialize)]
pub struct PingSecret {
    ping_url: String,
    ping_token: String,
}

impl PingSecret {
    /// The URL a heartbeat job calls.
    pub fn ping_url(&self) -> &str {
        &self.ping_url
    }

    /// The token itself, the last part of the URL.
    pub fn ping_token(&self) -> &str {
        &self.ping_token
    }
}

impl MonitorView {
    fn new(record: MonitorRecord, state: Option<MonitorState>) -> Self {
        Self {
            monitor: record.monitor,
            created_at: record.created_at,
            updated_at: record.updated_at,
            has_ping_token: record.has_ping_token,
            last_ping_at: record.last_ping_at,
            state,
            ping: None,
        }
    }
}

/// Whether the monitor is pinged by the target rather than checked.
fn is_heartbeat(check: &Check) -> bool {
    matches!(check, Check::Heartbeat(_))
}

/// A new ping token, its hash for storage, and what to show the caller.
fn new_ping_token(state: &ApiState) -> Result<(TokenHash, PingSecret), ApiError> {
    let token = random_token()?;
    let secret = PingSecret {
        ping_url: state.config().ping_url(&token),
        ping_token: token,
    };
    Ok((TokenHash::of(&secret.ping_token), secret))
}

async fn state_of(
    state: &ApiState,
    current: &CurrentUser,
    id: MonitorId,
) -> Result<Option<MonitorState>, ApiError> {
    let states = state.storage().account_states(current.account()).await?;
    Ok(states.into_iter().find(|(m, _)| *m == id).map(|(_, s)| s))
}

async fn view(
    state: &ApiState,
    current: &CurrentUser,
    record: MonitorRecord,
) -> Result<MonitorView, ApiError> {
    let monitor_state = state_of(state, current, record.monitor.id).await?;
    Ok(MonitorView::new(record, monitor_state))
}

/// `GET /monitors`.
pub(super) async fn list(
    State(state): State<ApiState>,
    current: CurrentUser,
) -> Result<Response, ApiError> {
    let account = current.account();
    let records = state.storage().monitors(account).await?;
    let mut states: HashMap<MonitorId, MonitorState> = state
        .storage()
        .account_states(account)
        .await?
        .into_iter()
        .collect();
    let views = records
        .into_iter()
        .map(|record| {
            let monitor_state = states.remove(&record.monitor.id);
            MonitorView::new(record, monitor_state)
        })
        .collect();
    Ok(List::all(views).into_response())
}

/// `GET /monitors/{id}`.
pub(super) async fn get(
    State(state): State<ApiState>,
    current: CurrentUser,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    let record = state
        .storage()
        .monitor(current.account(), MonitorId(id))
        .await?;
    Ok(axum::Json(view(&state, &current, record).await?).into_response())
}

/// `POST /monitors`.
pub(super) async fn create(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Json(input): Json<MonitorInput>,
) -> Result<Response, ApiError> {
    let monitor = input.into_monitor(MonitorId(0), false);
    let (record, ping) = create_monitor(&state, &current, monitor).await?;
    let mut view = MonitorView::new(record, None);
    view.ping = ping;
    Ok((StatusCode::CREATED, axum::Json(view)).into_response())
}

/// Creates a monitor for an owner or admin: validates it, applies the
/// deployment's limits, stores it and tells the engine. `monitor.id` is
/// ignored. A heartbeat monitor also gets a ping token, returned once.
pub async fn create_monitor(
    state: &ApiState,
    current: &CurrentUser,
    mut monitor: Monitor,
) -> Result<(MonitorRecord, Option<PingSecret>), ApiError> {
    current.require(Role::Admin)?;
    let account = current.account();
    monitor.name = monitor.name.trim().to_owned();
    monitor.validate()?;
    let existing = state.storage().count_monitors(account).await?;
    state.config().limits.allow_new(&monitor, existing)?;
    let ping = if is_heartbeat(&monitor.check) {
        Some(new_ping_token(state)?)
    } else {
        None
    };
    let record = state
        .storage()
        .create_monitor(
            account,
            &monitor,
            ping.as_ref().map(|(hash, _)| hash),
            state.now(),
        )
        .await?;
    state.events().monitor_changed(record.monitor.id);
    Ok((record, ping.map(|(_, secret)| secret)))
}

/// `PUT /monitors/{id}`: replaces the settings. A monitor that becomes a
/// heartbeat monitor gets a ping token, returned once; one that stops being
/// one loses it.
pub(super) async fn update(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
    Json(input): Json<MonitorInput>,
) -> Result<Response, ApiError> {
    let paused = input.paused;
    let monitor = input.into_monitor(MonitorId(id), false);
    let (record, ping) = update_monitor(&state, &current, monitor, paused).await?;
    let mut view = view(&state, &current, record).await?;
    view.ping = ping;
    Ok(axum::Json(view).into_response())
}

/// Replaces the settings of the monitor `monitor.id` for an owner or admin,
/// keeping its paused flag unless `paused` is given. A monitor that becomes
/// a heartbeat monitor gets a ping token, returned once; one that stops
/// being one loses it.
pub async fn update_monitor(
    state: &ApiState,
    current: &CurrentUser,
    mut monitor: Monitor,
    paused: Option<bool>,
) -> Result<(MonitorRecord, Option<PingSecret>), ApiError> {
    current.require(Role::Admin)?;
    let account = current.account();
    let existing = state.storage().monitor(account, monitor.id).await?;
    monitor.name = monitor.name.trim().to_owned();
    monitor.paused = paused.unwrap_or(existing.monitor.paused);
    monitor.validate()?;
    state.config().limits.allow_settings(&monitor)?;
    let now = state.now();
    let heartbeat = is_heartbeat(&monitor.check);
    let ping = if heartbeat && !existing.has_ping_token {
        Some(new_ping_token(state)?)
    } else {
        None
    };
    let mut record = state
        .storage()
        .update_monitor(account, &monitor, now)
        .await?;
    if let Some((hash, _)) = &ping {
        state
            .storage()
            .set_ping_token(account, monitor.id, Some(hash), now)
            .await?;
        record.has_ping_token = true;
    } else if !heartbeat && existing.has_ping_token {
        state
            .storage()
            .set_ping_token(account, monitor.id, None, now)
            .await?;
        record.has_ping_token = false;
    }
    state.events().monitor_changed(monitor.id);
    Ok((record, ping.map(|(_, secret)| secret)))
}

/// `DELETE /monitors/{id}`: also deletes its results and incidents.
pub(super) async fn delete(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    delete_monitor(&state, &current, MonitorId(id)).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Deletes a monitor, with its results and incidents, for an owner or
/// admin, and tells the engine.
pub async fn delete_monitor(
    state: &ApiState,
    current: &CurrentUser,
    id: MonitorId,
) -> Result<(), ApiError> {
    current.require(Role::Admin)?;
    state
        .storage()
        .delete_monitor(current.account(), id)
        .await?;
    state.events().monitor_removed(id);
    Ok(())
}

/// `POST /monitors/{id}/pause`.
pub(super) async fn pause(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    let record = set_paused(&state, &current, MonitorId(id), true).await?;
    Ok(axum::Json(view(&state, &current, record).await?).into_response())
}

/// `POST /monitors/{id}/resume`.
pub(super) async fn resume(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    let record = set_paused(&state, &current, MonitorId(id), false).await?;
    Ok(axum::Json(view(&state, &current, record).await?).into_response())
}

/// Pauses or resumes a monitor for an owner or admin, telling the engine
/// if that changed anything.
pub async fn set_paused(
    state: &ApiState,
    current: &CurrentUser,
    id: MonitorId,
    paused: bool,
) -> Result<MonitorRecord, ApiError> {
    current.require(Role::Admin)?;
    let account = current.account();
    let mut record = state.storage().monitor(account, id).await?;
    if record.monitor.paused != paused {
        record.monitor.paused = paused;
        record = state
            .storage()
            .update_monitor(account, &record.monitor, state.now())
            .await?;
        state.events().monitor_changed(id);
    }
    Ok(record)
}

/// `POST /monitors/{id}/ping-token`: replaces a heartbeat monitor's ping
/// token. The old token stops working at once.
pub(super) async fn regenerate_ping_token(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    let secret = new_monitor_ping_token(&state, &current, MonitorId(id)).await?;
    Ok(axum::Json(secret).into_response())
}

/// Replaces a heartbeat monitor's ping token for an owner or admin and
/// returns the new one, the only time it is shown. The old token stops
/// working at once.
pub async fn new_monitor_ping_token(
    state: &ApiState,
    current: &CurrentUser,
    id: MonitorId,
) -> Result<PingSecret, ApiError> {
    current.require(Role::Admin)?;
    let account = current.account();
    let record = state.storage().monitor(account, id).await?;
    if !is_heartbeat(&record.monitor.check) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "not_heartbeat",
            "only heartbeat monitors have a ping token",
        ));
    }
    let (hash, secret) = new_ping_token(state)?;
    state
        .storage()
        .set_ping_token(account, record.monitor.id, Some(&hash), state.now())
        .await?;
    Ok(secret)
}
