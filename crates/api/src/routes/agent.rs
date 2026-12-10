//! The endpoints push agents call: `GET /api/v1/agent/config` and
//! `POST /api/v1/agent/results`. See [`uptimefish_core::agent`] for the
//! contract.
//!
//! Both authenticate with an agent token alone ([`CurrentAgent`]), which
//! also counts as the agent's liveness. Everything is scoped to the token's
//! agent: it sees only the monitors assigned to it, and results are taken
//! only for those monitors, so neither another account's monitors nor
//! another agent's can be read or written.
//!
//! A batch's body is read only after the token checks out, and is capped
//! twice: at [`MAX_BATCH_BODY_BYTES`] as sent, and at
//! [`MAX_BATCH_JSON_BYTES`] once a gzip body is inflated, so a small
//! compressed body cannot expand without limit.

use std::collections::HashMap;
use std::io::Read;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};
use uptimefish_core::agent::{
    AgentConfig, AgentInfo, AgentResult, BatchReply, MAX_BATCH_BODY_BYTES, MAX_BATCH_JSON_BYTES,
    MAX_BATCH_RESULTS, RejectReason, Rejected, ResultBatch, valid_batch_id,
};
use uptimefish_core::{CheckResult, MonitorId};

use crate::auth::CurrentAgent;
use crate::auth::token::hex;
use crate::error::ApiError;
use crate::state::ApiState;

/// `GET /agent/config`: the agent's monitors that are not paused. The
/// `ETag` is a hash of the body, so `If-None-Match` with it answers 304
/// while nothing the agent runs has changed.
pub(super) async fn config(
    State(state): State<ApiState>,
    current: CurrentAgent,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let agent = current.agent;
    let monitors = state
        .storage()
        .agent_monitors(agent.account, agent.id)
        .await?
        .into_iter()
        .filter(|record| !record.monitor.paused)
        .map(|record| record.monitor)
        .collect();
    let config = AgentConfig {
        agent: AgentInfo {
            id: agent.id,
            name: agent.name,
        },
        monitors,
    };
    let body = serde_json::to_vec(&config).map_err(|error| ApiError::log("agent config", error))?;
    let etag = format!("\"{}\"", hex(&Sha256::digest(&body)[..16]));
    let etag = HeaderValue::from_str(&etag).map_err(|error| ApiError::log("etag", error))?;
    if matches_etag(&headers, &etag) {
        return Ok((StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response());
    }
    Ok((
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            ),
            (header::ETAG, etag),
        ],
        body,
    )
        .into_response())
}

/// Whether `If-None-Match` lists `etag`, weakly compared, or is `*`.
fn matches_etag(headers: &HeaderMap, etag: &HeaderValue) -> bool {
    let etag = etag.as_bytes();
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag).as_bytes() == etag)
}

/// `POST /agent/results`: takes one [`ResultBatch`] and answers a
/// [`BatchReply`]. A batch id seen before answers `duplicate: true` and
/// takes nothing. Each result is checked on its own; refused ones are
/// listed and the rest are taken. The reply waits until the engine has
/// stored them; if it cannot within the configured time, it is 503
/// `retry_later` and the batch id is not remembered, so the agent sends the
/// batch again.
pub(super) async fn results(
    State(state): State<ApiState>,
    current: CurrentAgent,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let agent = current.agent;
    let json = read_body(&headers, body).await?;
    let batch: ResultBatch = serde_json::from_slice(&json).map_err(|error| {
        if error.is_data() {
            ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_body",
                "the batch does not have the expected shape",
            )
        } else {
            ApiError::new(StatusCode::BAD_REQUEST, "invalid_json", "malformed JSON")
        }
    })?;
    if !valid_batch_id(&batch.batch_id) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_batch_id",
            "batch_id must be 1 to 64 ASCII letters, digits, '-', '_', '.' or ':'",
        ));
    }
    if batch.results.len() > MAX_BATCH_RESULTS {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "too_many_results",
            "a batch may hold at most 1000 results",
        ));
    }

    let now = state.now();
    // Only this agent's own monitors, in its own account. Paused or not.
    let assigned: HashMap<MonitorId, bool> = state
        .storage()
        .agent_monitors(agent.account, agent.id)
        .await?
        .into_iter()
        .map(|record| (record.monitor.id, record.monitor.paused))
        .collect();
    let mut accepted: Vec<CheckResult> = Vec::new();
    let mut rejected = Vec::new();
    for (index, result) in batch.results.into_iter().enumerate() {
        match check(&assigned, &result, now) {
            Ok(()) => accepted.push(result.into_result(agent.id)),
            Err(reason) => rejected.push(Rejected {
                index: u32::try_from(index).unwrap_or(u32::MAX),
                monitor: result.monitor,
                reason,
            }),
        }
    }

    let duplicate = || {
        axum::Json(BatchReply {
            accepted: 0,
            duplicate: true,
            rejected: Vec::new(),
        })
        .into_response()
    };
    if state
        .storage()
        .agent_batch_seen(agent.id, &batch.batch_id)
        .await?
    {
        return Ok(duplicate());
    }
    // Each monitor's results in time order; the sort is stable, so equal
    // times keep the batch's order.
    accepted.sort_by_key(|result| result.started_at);
    let reply = BatchReply {
        accepted: u32::try_from(accepted.len()).unwrap_or(u32::MAX),
        duplicate: false,
        rejected,
    };
    // The batch id is remembered only once its results are stored. If the
    // process stops in between, the agent sends the batch again, which is
    // harmless: storage keeps one copy of each agent result, and the engine
    // applies none that is no newer than one already applied.
    if !accepted.is_empty() {
        let handled = state.events().agent_results(accepted);
        let timeout = state.config().agent_results_timeout;
        if !tokio::time::timeout(timeout, handled)
            .await
            .unwrap_or(false)
        {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "retry_later",
                "the results could not be stored yet; send the batch again",
            )
            .with_retry_after(RETRY_AFTER));
        }
    }
    if !state
        .storage()
        .record_agent_batch(agent.id, &batch.batch_id, now)
        .await?
    {
        // The same batch, sent twice at once, was handled by both.
        return Ok(duplicate());
    }
    Ok(axum::Json(reply).into_response())
}

/// How long an agent should wait before sending a batch the server could
/// not store.
const RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(5);

/// Why `result` is refused, if it is.
fn check(
    assigned: &HashMap<MonitorId, bool>,
    result: &AgentResult,
    now: uptimefish_core::Timestamp,
) -> Result<(), RejectReason> {
    match assigned.get(&result.monitor) {
        None => return Err(RejectReason::NotAssigned),
        Some(true) => return Err(RejectReason::Paused),
        Some(false) => {}
    }
    result.check_times(now)
}

/// Reads a batch body: `application/json`, at most
/// [`MAX_BATCH_BODY_BYTES`] as sent and [`MAX_BATCH_JSON_BYTES`] inflated.
async fn read_body(headers: &HeaderMap, body: Body) -> Result<Bytes, ApiError> {
    let json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"));
    if !json {
        return Err(ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "expected Content-Type: application/json",
        ));
    }
    let gzip = match headers.get(header::CONTENT_ENCODING) {
        None => false,
        Some(value) if value.as_bytes().eq_ignore_ascii_case(b"identity") => false,
        Some(value) if value.as_bytes().eq_ignore_ascii_case(b"gzip") => true,
        Some(_) => {
            return Err(ApiError::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported_encoding",
                "the body must be sent as is or with Content-Encoding: gzip",
            ));
        }
    };
    let raw = axum::body::to_bytes(body, MAX_BATCH_BODY_BYTES)
        .await
        .map_err(|_| too_large())?;
    if !gzip {
        return Ok(raw);
    }
    let limit = u64::try_from(MAX_BATCH_JSON_BYTES).unwrap_or(u64::MAX);
    let mut inflated = Vec::new();
    flate2::read::GzDecoder::new(raw.as_ref())
        .take(limit + 1)
        .read_to_end(&mut inflated)
        .map_err(|_| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_gzip",
                "the body is not valid gzip",
            )
        })?;
    if inflated.len() > MAX_BATCH_JSON_BYTES {
        return Err(too_large());
    }
    Ok(Bytes::from(inflated))
}

fn too_large() -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "payload_too_large",
        "a batch may be at most 256 KiB as sent and 1 MiB uncompressed",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn etags_match_strongly_weakly_or_by_star() {
        let etag = HeaderValue::from_static("\"abc\"");
        let with = |value: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static(value));
            matches_etag(&headers, &etag)
        };
        assert!(with("\"abc\""));
        assert!(with("W/\"abc\""));
        assert!(with("\"x\", \"abc\""));
        assert!(with("*"));
        assert!(!with("\"abd\""));
        assert!(!with("abc"));
        assert!(!matches_etag(&HeaderMap::new(), &etag));
    }
}
