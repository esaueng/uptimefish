//! Monitors: create, read, update, delete, pause, resume and heartbeat
//! ping tokens.
//!
//! Every change is validated by [`Monitor::validate`], checked against the
//! deployment's [`Limits`](uptimefish_core::Limits), written to storage and
//! then reported to [`MonitorEvents`](crate::MonitorEvents).
//!
//! A heartbeat monitor gets a ping token when it is created, or when another
//! monitor becomes one. The token is returned once, with its ping URL; storage
//! keeps only its hash, and regenerating it replaces the old one.
//!
//! A monitor runs from the server's own nodes unless it is assigned to one
//! of the account's push agents (`agent`). Only while agents are enabled
//! can a monitor be assigned to one, and never a heartbeat monitor, which
//! is pinged rather than checked.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use uptimefish_core::time::millis;
use uptimefish_core::{Check, Interval, LocationId, Monitor, MonitorId, MonitorState, Timestamp};
use uptimefish_storage::{MonitorGroupId, MonitorRecord, Role, TagId, TokenHash};

use super::List;
use super::dashboard::{
    MonitorQuery, MonitorStatus, Row, SortKey, filter_and_sort, in_maintenance, tags_by_monitor,
};
use crate::auth::token::random_token;
use crate::auth::{Admin, CurrentUser, RequireRole};
use crate::error::ApiError;
use crate::extract::{Json, Path, Query};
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
    /// The group to put it in, or `null` for none. Create: defaults to
    /// none. Update: left out keeps the current group.
    #[serde(default, deserialize_with = "present")]
    group: Option<Option<MonitorGroupId>>,
    /// Its tags. Create: defaults to none. Update: left out keeps them.
    #[serde(default)]
    tags: Option<Vec<TagId>>,
    /// The push agent it runs from, or `null` for the server itself.
    /// Create: defaults to the server. Update: left out keeps it.
    #[serde(default, deserialize_with = "present")]
    agent: Option<Option<LocationId>>,
}

/// Tells a field set to `null` (`Some(None)`) from one left out (`None`).
fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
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
    group: Option<MonitorGroupId>,
    tags: Vec<TagId>,
    /// The push agent it runs from. Left out for the server itself, so
    /// monitors look as they did before agents existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<LocationId>,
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
    fn new(record: MonitorRecord, state: Option<MonitorState>, tags: Vec<TagId>) -> Self {
        Self {
            group: record.group,
            tags,
            agent: record.location,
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
    let id = record.monitor.id;
    let monitor_state = state_of(state, current, id).await?;
    let tags = tags_by_monitor(state, current)
        .await?
        .remove(&id)
        .unwrap_or_default();
    Ok(MonitorView::new(record, monitor_state, tags))
}

/// `GET /monitors`, filtered and sorted by the query.
pub(super) async fn list(
    State(state): State<ApiState>,
    current: CurrentUser,
    Query(query): Query<MonitorQuery>,
) -> Result<Response, ApiError> {
    if query.recent.is_some() {
        return Err(ApiError::bad_request("recent applies to /dashboard only"));
    }
    let account = current.account();
    let now = state.now();
    let records = state.storage().monitors(account).await?;
    let states: HashMap<MonitorId, MonitorState> = state
        .storage()
        .account_states(account)
        .await?
        .into_iter()
        .collect();
    let mut tags = tags_by_monitor(&state, &current).await?;
    let maintenance = in_maintenance(&state, &current, now).await?;
    let uptime: HashMap<MonitorId, f64> = if query.sort == Some(SortKey::Uptime) {
        state
            .storage()
            .monitor_summaries(account, 0, now)
            .await?
            .into_iter()
            .filter_map(|s| Some((s.monitor, s.uptime_24h.ratio()?)))
            .collect()
    } else {
        HashMap::new()
    };
    let mut rows: Vec<Row<'_>> = records
        .iter()
        .map(|record| {
            let id = record.monitor.id;
            let monitor_state = states.get(&id);
            Row {
                record,
                status: MonitorStatus::of(record, monitor_state),
                in_maintenance: maintenance.contains(&id),
                tags: tags.get(&id).map_or(&[], Vec::as_slice),
                last_change_at: monitor_state.and_then(|s| s.since),
                uptime_24h: uptime.get(&id).copied(),
            }
        })
        .collect();
    filter_and_sort(&mut rows, &query)?;
    let selected: Vec<MonitorId> = rows.iter().map(|row| row.record.monitor.id).collect();
    drop(rows);
    let mut by_id: HashMap<MonitorId, MonitorRecord> = records
        .into_iter()
        .map(|record| (record.monitor.id, record))
        .collect();
    let views = selected
        .into_iter()
        .filter_map(|id| {
            let record = by_id.remove(&id)?;
            let tags = tags.remove(&id).unwrap_or_default();
            Some(MonitorView::new(record, states.get(&id).copied(), tags))
        })
        .collect();
    Ok(List::all(views).into_response())
}

/// Checks that `monitor` may run from `agent`: agents are enabled, the
/// agent is one of the caller's, and the monitor is not a heartbeat
/// monitor. Running from the server itself is always allowed.
async fn check_agent(
    state: &ApiState,
    current: &CurrentUser,
    monitor: &Monitor,
    agent: Option<LocationId>,
) -> Result<(), ApiError> {
    let Some(agent) = agent else {
        return Ok(());
    };
    if !state.config().agents_enabled {
        return Err(ApiError::invalid("agents are not enabled on this server"));
    }
    if is_heartbeat(&monitor.check) {
        return Err(heartbeat_on_agent());
    }
    match state.storage().agent(current.account(), agent).await {
        Ok(_) => Ok(()),
        Err(uptimefish_storage::StorageError::NotFound) => {
            Err(ApiError::invalid(format!("agent {agent} does not exist")))
        }
        Err(error) => Err(error.into()),
    }
}

fn heartbeat_on_agent() -> ApiError {
    ApiError::invalid("a heartbeat monitor is pinged, so it cannot run from an agent")
}

/// Checks that a group and tags given for a monitor are the caller's,
/// before anything is written.
async fn check_labels(
    state: &ApiState,
    current: &CurrentUser,
    group: Option<Option<MonitorGroupId>>,
    tags: Option<&[TagId]>,
) -> Result<(), ApiError> {
    let account = current.account();
    if let Some(Some(group)) = group
        && !state
            .storage()
            .groups(account)
            .await?
            .iter()
            .any(|g| g.id == group)
    {
        return Err(ApiError::invalid(format!("group {group} does not exist")));
    }
    if let Some(tags) = tags
        && !tags.is_empty()
    {
        let owned: Vec<TagId> = state
            .storage()
            .tags(account)
            .await?
            .into_iter()
            .map(|t| t.id)
            .collect();
        if let Some(missing) = tags.iter().find(|t| !owned.contains(t)) {
            return Err(ApiError::invalid(format!("tag {missing} does not exist")));
        }
    }
    Ok(())
}

/// Sets a monitor's group and tags where given.
async fn apply_labels(
    state: &ApiState,
    current: &CurrentUser,
    record: &mut MonitorRecord,
    group: Option<Option<MonitorGroupId>>,
    tags: Option<&[TagId]>,
) -> Result<(), ApiError> {
    let account = current.account();
    let id = record.monitor.id;
    if let Some(group) = group
        && group != record.group
    {
        state
            .storage()
            .set_monitors_group(account, &[id], group, state.now())
            .await?;
        record.group = group;
    }
    if let Some(tags) = tags {
        state.storage().set_monitor_tags(account, id, tags).await?;
    }
    Ok(())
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
    Json(mut input): Json<MonitorInput>,
) -> Result<Response, ApiError> {
    let (group, tags) = (input.group.take(), input.tags.take());
    let agent = input.agent.take().flatten();
    check_labels(&state, &current, group, tags.as_deref()).await?;
    let monitor = input.into_monitor(MonitorId(0), false);
    let (mut record, ping) = create_monitor_at(&state, &current, monitor, agent).await?;
    apply_labels(&state, &current, &mut record, group, tags.as_deref()).await?;
    let mut tags = tags.unwrap_or_default();
    tags.sort();
    tags.dedup();
    let mut view = MonitorView::new(record, None, tags);
    view.ping = ping;
    Ok((StatusCode::CREATED, axum::Json(view)).into_response())
}

/// Creates a monitor for an owner or admin: validates it, applies the
/// deployment's limits, stores it and tells the engine. `monitor.id` is
/// ignored. A heartbeat monitor also gets a ping token, returned once.
pub async fn create_monitor(
    state: &ApiState,
    current: &CurrentUser,
    monitor: Monitor,
) -> Result<(MonitorRecord, Option<PingSecret>), ApiError> {
    create_monitor_at(state, current, monitor, None).await
}

/// [`create_monitor`], running from one of the account's push agents, or
/// from the server itself with `None`.
pub async fn create_monitor_at(
    state: &ApiState,
    current: &CurrentUser,
    mut monitor: Monitor,
    agent: Option<LocationId>,
) -> Result<(MonitorRecord, Option<PingSecret>), ApiError> {
    current.require(Role::Admin)?;
    let account = current.account();
    monitor.name = monitor.name.trim().to_owned();
    monitor.validate()?;
    check_agent(state, current, &monitor, agent).await?;
    let existing = state.storage().count_monitors(account).await?;
    state.config().limits.allow_new(&monitor, existing)?;
    let ping = if is_heartbeat(&monitor.check) {
        Some(new_ping_token(state)?)
    } else {
        None
    };
    let record = state
        .storage()
        .create_monitor_at(
            account,
            &monitor,
            ping.as_ref().map(|(hash, _)| hash),
            agent,
            state.now(),
        )
        .await?;
    state.events().monitor_changed(record.monitor.id);
    Ok((record, ping.map(|(_, secret)| secret)))
}

/// `PUT /monitors/{id}`: replaces the settings. A monitor that becomes a
/// heartbeat monitor gets a ping token, returned once; one that stops being
/// one loses it, and either way its state starts over.
pub(super) async fn update(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
    Json(mut input): Json<MonitorInput>,
) -> Result<Response, ApiError> {
    let paused = input.paused;
    let (group, tags) = (input.group.take(), input.tags.take());
    let agent = input.agent.take();
    // 404 before 422 for another account's monitor.
    state
        .storage()
        .monitor(current.account(), MonitorId(id))
        .await?;
    check_labels(&state, &current, group, tags.as_deref()).await?;
    let monitor = input.into_monitor(MonitorId(id), false);
    let (mut record, ping) = update_monitor_at(&state, &current, monitor, paused, agent).await?;
    apply_labels(&state, &current, &mut record, group, tags.as_deref()).await?;
    let mut view = view(&state, &current, record).await?;
    view.ping = ping;
    Ok(axum::Json(view).into_response())
}

/// Replaces the settings of the monitor `monitor.id` for an owner or admin,
/// keeping its paused flag unless `paused` is given. A monitor that becomes
/// a heartbeat monitor gets a ping token, returned once; one that stops
/// being one loses it. Either way its saved state starts over.
pub async fn update_monitor(
    state: &ApiState,
    current: &CurrentUser,
    monitor: Monitor,
    paused: Option<bool>,
) -> Result<(MonitorRecord, Option<PingSecret>), ApiError> {
    update_monitor_at(state, current, monitor, paused, None).await
}

/// [`update_monitor`], also moving it to one of the account's push agents,
/// or back to the server itself with `Some(None)`. `None` keeps where it
/// runs from.
pub async fn update_monitor_at(
    state: &ApiState,
    current: &CurrentUser,
    mut monitor: Monitor,
    paused: Option<bool>,
    agent: Option<Option<LocationId>>,
) -> Result<(MonitorRecord, Option<PingSecret>), ApiError> {
    current.require(Role::Admin)?;
    let account = current.account();
    let existing = state.storage().monitor(account, monitor.id).await?;
    monitor.name = monitor.name.trim().to_owned();
    monitor.paused = paused.unwrap_or(existing.monitor.paused);
    monitor.validate()?;
    state.config().limits.allow_settings(&monitor)?;
    let agent = agent.unwrap_or(existing.location);
    if agent != existing.location {
        check_agent(state, current, &monitor, agent).await?;
    } else if agent.is_some() && is_heartbeat(&monitor.check) {
        // Staying on its agent, which needs no other check, so a monitor
        // left on one while agents are disabled can still be edited.
        return Err(heartbeat_on_agent());
    }
    let now = state.now();
    let heartbeat = is_heartbeat(&monitor.check);
    let switched = heartbeat != is_heartbeat(&existing.monitor.check);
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
    if agent != existing.location {
        record = state
            .storage()
            .set_monitor_location(account, monitor.id, agent, now)
            .await?;
    }
    if switched {
        start_state_over(state, current, monitor.id, now).await?;
    }
    state.events().monitor_changed(monitor.id);
    Ok((record, ping.map(|(_, secret)| secret)))
}

/// Starts the saved state of a monitor that changed between a heartbeat
/// and an active check over (see [`MonitorState::start_over`]), so an
/// engine that loads it later, having not heard of the change, does not
/// count the old check's failures toward the new one. In particular, a
/// heartbeat monitor's next deadline counts from its last miss, which
/// another check's failure must not stand in for. An engine running now
/// does the same to the state it holds when it hears of the change.
async fn start_state_over(
    state: &ApiState,
    current: &CurrentUser,
    id: MonitorId,
    now: Timestamp,
) -> Result<(), ApiError> {
    if let Some(mut saved) = state_of(state, current, id).await? {
        saved.start_over(now);
        state.storage().save_state(id, &saved).await?;
    }
    Ok(())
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
