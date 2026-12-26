//! Notification channels and which monitors alert through them.
//!
//! Settings are validated by the notify crate against the deployment's
//! network policy. Responses never contain them: a channel shows its kind
//! and notify's [`RedactedChannel`] only, because its settings hold webhook
//! URLs, tokens and keys. So clients can change one setting without
//! re-entering the secrets they cannot see, an update's `config` is merged
//! onto the stored one when the kind is unchanged: an omitted field keeps
//! its stored value, and `null` clears an optional one.

use std::collections::BTreeSet;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uptimefish_core::{MonitorId, Timestamp};
use uptimefish_notify::{ChannelConfig, DeliveryError, Event, EventKind, RedactedChannel};
use uptimefish_storage::{
    Channel, ChannelConfig as StoredConfig, ChannelId, ChannelInput, DeliveryKey, EMAIL_KIND,
    NewDelivery, Role, record_delivery_with_retries,
};

use super::List;
use crate::auth::{Admin, CurrentUser, RequireRole};
use crate::error::ApiError;
use crate::extract::{Json, Path};
use crate::state::ApiState;

/// A channel as the API shows it, without secrets.
#[derive(Debug, Serialize)]
struct ChannelView {
    id: ChannelId,
    name: String,
    kind: String,
    enabled: bool,
    config: Option<RedactedChannel>,
    created_at: Timestamp,
    updated_at: Timestamp,
}

impl From<Channel> for ChannelView {
    fn from(channel: Channel) -> Self {
        // A config this version cannot read shows as `null`, not an error,
        // so the channel can still be listed and replaced.
        let config = parse(channel.config.expose().clone())
            .ok()
            .map(|config| config.redacted());
        Self {
            id: channel.id,
            name: channel.name,
            kind: channel.kind,
            enabled: channel.enabled,
            config,
            created_at: channel.created_at,
            updated_at: channel.updated_at,
        }
    }
}

fn parse(value: Value) -> Result<ChannelConfig, serde_json::Error> {
    serde_json::from_value(value)
}

/// Parses and validates settings from a request, returning them with their
/// kind and in their stored form.
fn checked(state: &ApiState, value: Value) -> Result<(ChannelConfig, StoredConfig), ApiError> {
    let config = parse(value).map_err(|error| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_body",
            format!("config: {error}"),
        )
    })?;
    config
        .validate_for(&state.config().network)
        .map_err(|error| ApiError::invalid(error.to_string()))?;
    let stored = serde_json::to_value(&config)
        .map_err(|error| ApiError::log("channel serialisation failed", error))?;
    Ok((config, StoredConfig::new(stored)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NewChannel {
    name: String,
    #[serde(default = "enabled")]
    enabled: bool,
    /// notify's `ChannelConfig`, tagged by `kind`.
    config: Value,
}

fn enabled() -> bool {
    true
}

/// Changes to a channel; `None` keeps a field. See the module docs for how
/// `config` merges with the stored settings.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelChange {
    pub name: Option<String>,
    pub enabled: Option<bool>,
    pub config: Option<Value>,
}

/// `GET /channels`.
pub(super) async fn list(
    State(state): State<ApiState>,
    current: CurrentUser,
) -> Result<Response, ApiError> {
    let channels = state.storage().channels(current.account()).await?;
    Ok(List::all(channels.into_iter().map(ChannelView::from).collect()).into_response())
}

/// `GET /channels/{id}`.
pub(super) async fn get(
    State(state): State<ApiState>,
    current: CurrentUser,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    let channel = state
        .storage()
        .channel(current.account(), ChannelId(id))
        .await?;
    Ok(axum::Json(ChannelView::from(channel)).into_response())
}

/// `POST /channels`.
pub(super) async fn create(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Json(body): Json<NewChannel>,
) -> Result<Response, ApiError> {
    let channel = create_channel(&state, &current, &body.name, body.enabled, body.config).await?;
    Ok((StatusCode::CREATED, axum::Json(ChannelView::from(channel))).into_response())
}

/// Creates a channel for an owner or admin. `config` is notify's
/// `ChannelConfig` as JSON, tagged by `kind`; it is validated against the
/// deployment's network policy.
pub async fn create_channel(
    state: &ApiState,
    current: &CurrentUser,
    name: &str,
    enabled: bool,
    config: Value,
) -> Result<Channel, ApiError> {
    current.require(Role::Admin)?;
    let (config, stored) = checked(state, config)?;
    let input = ChannelInput {
        name: name.trim().to_owned(),
        kind: config.redacted().kind.to_owned(),
        config: stored,
        enabled,
    };
    Ok(state
        .storage()
        .create_channel(current.account(), &input, state.now())
        .await?)
}

/// `PATCH /channels/{id}`: changes the given fields. See the module docs for
/// how `config` merges with the stored settings.
pub(super) async fn update(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
    Json(body): Json<ChannelChange>,
) -> Result<Response, ApiError> {
    let channel = update_channel(&state, &current, ChannelId(id), body).await?;
    Ok(axum::Json(ChannelView::from(channel)).into_response())
}

/// Changes a channel for an owner or admin. A `config` of the stored kind
/// (or naming none) is laid over the stored settings, so omitted fields,
/// such as secrets the caller cannot see, keep their values and `null`
/// clears an optional one. A `config` of another kind replaces them.
pub async fn update_channel(
    state: &ApiState,
    current: &CurrentUser,
    id: ChannelId,
    change: ChannelChange,
) -> Result<Channel, ApiError> {
    current.require(Role::Admin)?;
    let account = current.account();
    let channel = state.storage().channel(account, id).await?;
    let (kind, config) = match change.config {
        Some(update) => {
            let merged = merge_config(channel.config.expose(), update);
            let (config, stored) = checked(state, merged)?;
            (config.redacted().kind.to_owned(), stored)
        }
        None => (channel.kind.clone(), channel.config.clone()),
    };
    let input = ChannelInput {
        name: change
            .name
            .map_or(channel.name, |name| name.trim().to_owned()),
        kind,
        config,
        enabled: change.enabled.unwrap_or(channel.enabled),
    };
    Ok(state
        .storage()
        .update_channel(account, channel.id, &input, state.now())
        .await?)
}

/// Lays `update` over `stored` when both are objects of the same `kind`
/// (or `update` names none). Otherwise `update` replaces `stored` whole.
fn merge_config(stored: &Value, update: Value) -> Value {
    let (Value::Object(stored), Value::Object(mut update)) = (stored, update.clone()) else {
        return update;
    };
    let same_kind = match update.get("kind") {
        None => true,
        Some(kind) => stored.get("kind") == Some(kind),
    };
    if !same_kind {
        return Value::Object(update);
    }
    for (key, value) in stored {
        update.entry(key.clone()).or_insert_with(|| value.clone());
    }
    Value::Object(update)
}

/// `DELETE /channels/{id}`.
pub(super) async fn delete(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    state
        .storage()
        .delete_channel(current.account(), ChannelId(id))
        .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST /channels/{id}/test`: sends a test notification now and logs the
/// delivery. 200 when delivered; 503 when the destination failed in a way
/// that may pass later; 502 when it refused; 429 when the account's monthly
/// email allowance is used up. Error codes are `delivery_` plus notify's
/// delivery code, such as `delivery_timeout`.
pub(super) async fn test(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    test_channel(&state, &current, ChannelId(id)).await?;
    Ok(axum::Json(serde_json::json!({ "delivered": true })).into_response())
}

/// Sends a test notification through a channel for an owner or admin, and
/// logs the delivery. Errors are as for `POST /channels/{id}/test`.
pub async fn test_channel(
    state: &ApiState,
    current: &CurrentUser,
    id: ChannelId,
) -> Result<(), ApiError> {
    current.require(Role::Admin)?;
    let account = current.account();
    let channel = state.storage().channel(account, id).await?;
    let config = parse(channel.config.expose().clone())
        .map_err(|error| ApiError::log("stored channel config is unreadable", error))?;
    let now = state.now();
    if channel.kind == EMAIL_KIND {
        let sent = state
            .storage()
            .count_monthly_deliveries(account, EMAIL_KIND, now)
            .await?;
        if !state.config().limits.allow_alert_email(sent) {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "email_limit_reached",
                "this month's alert email allowance is used up",
            ));
        }
    }
    let event = Event::new(EventKind::Test);
    let outcome = match tokio::time::timeout(
        state.config().test_notification_timeout,
        state.dispatcher().send(account.get(), &config, &event),
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(_) => Err(DeliveryError::Timeout),
    };
    let delivery = NewDelivery {
        account,
        channel: Some(channel.id),
        incident: None,
        channel_kind: channel.kind.clone(),
        event: "test".into(),
        at: now,
        ok: outcome.is_ok(),
        error_code: outcome.as_ref().err().map(|error| error.code().to_owned()),
        key: DeliveryKey::random(),
        outbox: None,
        lease_epoch: None,
        subscriber: None,
    };
    record_delivery_with_retries(&delivery, || state.storage().record_delivery(&delivery)).await?;
    outcome.map_err(delivery_error)
}

fn delivery_error(error: DeliveryError) -> ApiError {
    let code = format!("delivery_{}", error.code());
    if error.is_retryable() {
        let api = ApiError::new(StatusCode::SERVICE_UNAVAILABLE, code, error.to_string());
        match error.retry_after() {
            Some(after) => api.with_retry_after(after),
            None => api,
        }
    } else {
        ApiError::new(StatusCode::BAD_GATEWAY, code, error.to_string())
    }
}

/// `GET /monitors/{id}/channels`: the channels that alert for a monitor.
pub(super) async fn for_monitor(
    State(state): State<ApiState>,
    current: CurrentUser,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    let account = current.account();
    let monitor = state.storage().monitor(account, MonitorId(id)).await?;
    let channels = state
        .storage()
        .monitor_channels(account, monitor.monitor.id)
        .await?;
    Ok(List::all(channels.into_iter().map(ChannelView::from).collect()).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ChannelSet {
    channels: Vec<ChannelId>,
}

/// `PUT /monitors/{id}/channels`: replaces the set.
pub(super) async fn set_for_monitor(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
    Json(body): Json<ChannelSet>,
) -> Result<Response, ApiError> {
    let ids: BTreeSet<ChannelId> = body.channels.into_iter().collect();
    replace(&state, &current, MonitorId(id), ids).await
}

/// `PUT /monitors/{id}/channels/{channel}`: adds one channel.
pub(super) async fn link(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path((id, channel)): Path<(u64, u64)>,
) -> Result<Response, ApiError> {
    let monitor = MonitorId(id);
    add_monitor_channel(&state, &current, monitor, ChannelId(channel)).await?;
    let channels = state
        .storage()
        .monitor_channels(current.account(), monitor)
        .await?;
    Ok(List::all(channels.into_iter().map(ChannelView::from).collect()).into_response())
}

/// `DELETE /monitors/{id}/channels/{channel}`: removes one channel.
pub(super) async fn unlink(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path((id, channel)): Path<(u64, u64)>,
) -> Result<Response, ApiError> {
    let mut ids = linked(&state, &current, MonitorId(id)).await?;
    if !ids.remove(&ChannelId(channel)) {
        return Err(ApiError::not_found());
    }
    replace(&state, &current, MonitorId(id), ids).await
}

async fn linked(
    state: &ApiState,
    current: &CurrentUser,
    monitor: MonitorId,
) -> Result<BTreeSet<ChannelId>, ApiError> {
    let channels = state
        .storage()
        .monitor_channels(current.account(), monitor)
        .await?;
    Ok(channels.into_iter().map(|channel| channel.id).collect())
}

async fn replace(
    state: &ApiState,
    current: &CurrentUser,
    monitor: MonitorId,
    ids: BTreeSet<ChannelId>,
) -> Result<Response, ApiError> {
    let channels = set_monitor_channels(state, current, monitor, ids).await?;
    Ok(List::all(channels.into_iter().map(ChannelView::from).collect()).into_response())
}

/// Replaces the channels that alert for a monitor, for an owner or admin,
/// tells the engine and returns the new set. 404, changing nothing, if the
/// monitor or any channel is not the caller's.
pub async fn set_monitor_channels(
    state: &ApiState,
    current: &CurrentUser,
    monitor: MonitorId,
    ids: BTreeSet<ChannelId>,
) -> Result<Vec<Channel>, ApiError> {
    current.require(Role::Admin)?;
    let account = current.account();
    let ids: Vec<ChannelId> = ids.into_iter().collect();
    state
        .storage()
        .set_monitor_channels(account, monitor, &ids)
        .await?;
    state.events().monitor_changed(monitor);
    Ok(state.storage().monitor_channels(account, monitor).await?)
}

/// Adds a channel to those that alert for a monitor, for an owner or admin,
/// keeping the others, and tells the engine. 404, changing nothing, if the
/// monitor or the channel is not the caller's.
pub async fn add_monitor_channel(
    state: &ApiState,
    current: &CurrentUser,
    monitor: MonitorId,
    channel: ChannelId,
) -> Result<(), ApiError> {
    current.require(Role::Admin)?;
    let added = state
        .storage()
        .add_monitor_channel(current.account(), monitor, channel)
        .await?;
    if added {
        state.events().monitor_changed(monitor);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn merge_keeps_omitted_fields_of_the_same_kind() {
        let stored =
            json!({"kind": "webhook", "url": "https://h.example/x", "signing_secret": "s"});
        assert_eq!(
            merge_config(&stored, json!({"headers": []})),
            json!({"kind": "webhook", "url": "https://h.example/x", "signing_secret": "s", "headers": []})
        );
        assert_eq!(
            merge_config(&stored, json!({"kind": "webhook", "signing_secret": null})),
            json!({"kind": "webhook", "url": "https://h.example/x", "signing_secret": null})
        );
        assert_eq!(
            merge_config(
                &stored,
                json!({"kind": "slack", "url": "https://hooks.slack.com/a"})
            ),
            json!({"kind": "slack", "url": "https://hooks.slack.com/a"})
        );
    }
}
