//! Heartbeat pings: `GET`, `POST` or `HEAD /ping/{token}`, unauthenticated.
//!
//! A cron job or backup script calls its monitor's ping URL when it runs.
//! The token is the only credential, so an unknown token and a paused
//! monitor get the same 404, and nothing in the response says which
//! monitor or account the token belongs to. Pings are rate-limited per
//! client IP and per token, and a request body is never read: one declared
//! larger than 1 KiB is refused outright.

use axum::extract::State;
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use uptimeworker_storage::{StorageError, TokenHash};

use crate::auth::client_ip;
use crate::auth::token::MAX_TOKEN_BYTES;
use crate::error::ApiError;
use crate::extract::Path;
use crate::state::ApiState;

/// Largest request body a ping may declare.
pub(crate) const MAX_PING_BODY: u64 = 1024;

pub(super) async fn ping(
    State(state): State<ApiState>,
    parts: Parts,
    Path(token): Path<String>,
) -> Result<Response, ApiError> {
    let declared = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if declared.is_some_and(|length| length > MAX_PING_BODY) {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "a ping body must be at most 1 KiB",
        ));
    }
    let now = state.now();
    let limiters = state.limiters();
    let ip = client_ip(state.config(), &parts.headers, &parts.extensions);
    limiters
        .ping_ip
        .take(&ip, now)
        .map_err(ApiError::rate_limited)?;
    if token.is_empty() || token.len() > MAX_TOKEN_BYTES {
        return Err(ApiError::not_found());
    }
    let hash = TokenHash::of(&token);
    limiters
        .ping_token
        .take(hash.as_bytes(), now)
        .map_err(ApiError::rate_limited)?;

    let monitor = state.storage().monitor_by_ping_token(&hash).await?;
    let Some(record) = monitor.filter(|record| !record.monitor.paused) else {
        return Err(ApiError::not_found());
    };
    let id = record.monitor.id;
    match state.storage().record_ping(id, now).await {
        Ok(()) => {}
        Err(StorageError::NotFound) => return Err(ApiError::not_found()),
        Err(error) => return Err(error.into()),
    }
    state.events().heartbeat(id, now);
    Ok((
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        "OK\n",
    )
        .into_response())
}
