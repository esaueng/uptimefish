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

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;
use uptimefish_core::agent::{
    AgentConfig, AgentInfo, AgentResult, BatchReply, MAX_BATCH_BODY_BYTES, MAX_BATCH_JSON_BYTES,
    MAX_BATCH_RESULTS, RejectReason, Rejected, ResultBatch, valid_batch_id,
};
use uptimefish_core::schedule::slot_start;
use uptimefish_core::{CheckResult, Interval, LocationId, MonitorId};

use crate::auth::CurrentAgent;
use crate::auth::rate_limit::agent_results_scale;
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
/// listed and the rest are taken. Of the results taken for one monitor's
/// schedule slot, only the first is stored, since an agent runs each slot
/// once. The results stored count against the agent's allowance,
/// [`AGENT_CATCH_UP`](crate::auth::rate_limit::AGENT_CATCH_UP) times what
/// its active monitors produce and at least
/// [`AGENT_RESULTS_PER_AGENT`](crate::auth::rate_limit::AGENT_RESULTS_PER_AGENT);
/// past it, the batch is refused with 429 and nothing in it is taken.
/// The reply waits until the engine has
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
    let assigned: HashMap<MonitorId, Assigned> = state
        .storage()
        .agent_monitors(agent.account, agent.id)
        .await?
        .into_iter()
        .map(|record| {
            let monitor = record.monitor;
            let assigned = Assigned {
                paused: monitor.paused,
                interval: monitor.interval,
            };
            (monitor.id, assigned)
        })
        .collect();
    let mut accepted: Vec<CheckResult> = Vec::new();
    let mut taken = 0_u32;
    let mut slots = HashSet::new();
    let mut rejected = Vec::new();
    for (index, result) in batch.results.into_iter().enumerate() {
        match check(&assigned, &result, now) {
            Ok(interval) => {
                taken += 1;
                // An agent runs a monitor once per schedule slot, and
                // storage keeps one result per slot, so a second one in the
                // batch is taken but not handed on: it would be skipped.
                let slot = slot_start(result.monitor, interval, result.started_at);
                if slots.insert((result.monitor, slot)) {
                    accepted.push(result.into_result(agent.id));
                }
            }
            Err(reason) => rejected.push(Rejected {
                index: u32::try_from(index).unwrap_or(u32::MAX),
                monitor: result.monitor,
                reason,
            }),
        }
    }

    // One copy of a batch at a time. A request that gave up waiting leaves
    // its results with the engine, and the claim with them until the engine
    // is done, so the agent's retries meanwhile queue nothing more.
    let Some(claim) = state.agent_batches().claim(agent.id, &batch.batch_id) else {
        return Err(retry_later(
            "this batch is still being processed; send it again later",
        ));
    };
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
    // Each result handed on costs a database write; this agent may hand on
    // only so many a minute. A 429 takes nothing, so the agent sends the
    // batch again after the wait.
    let cost = u32::try_from(accepted.len()).unwrap_or(u32::MAX);
    if cost > 0 {
        // Scaled to what the agent's active monitors produce, so an agent
        // with many can still catch up after an outage.
        let per_minute: f64 = assigned
            .values()
            .filter(|monitor| !monitor.paused)
            .map(|monitor| 60.0 / f64::from(monitor.interval.as_secs()))
            .sum();
        state
            .limiters()
            .agent_results
            .take_n_scaled(&agent.id.get(), cost, agent_results_scale(per_minute), now)
            .map_err(ApiError::rate_limited)?;
    }
    // Each monitor's results in time order; the sort is stable, so equal
    // times keep the batch's order.
    accepted.sort_by_key(|result| result.started_at);
    let reply = BatchReply {
        accepted: taken,
        duplicate: false,
        rejected,
    };
    // The batch id is remembered only once its results are stored. If the
    // process stops in between, the agent sends the batch again, which is
    // harmless: storage keeps one copy of each agent result, and the engine
    // applies none that is no newer than one already applied.
    let _claim = if accepted.is_empty() {
        claim
    } else {
        let handled = state.events().agent_results(accepted);
        let (done, waited) = oneshot::channel();
        tokio::spawn(async move {
            let handled = handled.await;
            // Back to the request, which keeps the claim until it has
            // recorded the batch; if it stopped waiting, the claim is
            // dropped here, now that the engine is done with the batch.
            let _ = done.send((handled, claim));
        });
        let timeout = state.config().agent_results_timeout;
        match tokio::time::timeout(timeout, waited).await {
            Ok(Ok((true, claim))) => claim,
            _ => {
                return Err(retry_later(
                    "the results could not be stored yet; send the batch again",
                ));
            }
        }
    };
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

/// A 503 that asks the agent to send the batch again after [`RETRY_AFTER`].
fn retry_later(message: &'static str) -> ApiError {
    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "retry_later", message)
        .with_retry_after(RETRY_AFTER)
}

/// Batches being processed, by agent and batch id, so a copy of one sent
/// while the first is still with the engine (as after the first request
/// timed out) is turned away instead of queued again. Each entry lasts
/// until the engine is done with its batch. The engine's cap on queued
/// results, and each agent's rate limit, bound how many there are.
#[derive(Debug, Default)]
pub(crate) struct BatchesInFlight(Mutex<HashSet<(LocationId, String)>>);

impl BatchesInFlight {
    /// Claims the batch, or `None` if it is being processed already.
    fn claim(self: &Arc<Self>, agent: LocationId, batch_id: &str) -> Option<BatchClaim> {
        let key = (agent, batch_id.to_owned());
        let mut batches = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if !batches.insert(key.clone()) {
            return None;
        }
        Some(BatchClaim {
            batches: self.clone(),
            key,
        })
    }
}

/// Holds a batch in [`BatchesInFlight`] until dropped.
#[derive(Debug)]
struct BatchClaim {
    batches: Arc<BatchesInFlight>,
    key: (LocationId, String),
}

impl Drop for BatchClaim {
    fn drop(&mut self) {
        let mut batches = self.batches.0.lock().unwrap_or_else(|e| e.into_inner());
        batches.remove(&self.key);
    }
}

/// What a batch needs to know of a monitor assigned to its agent.
#[derive(Debug, Clone, Copy)]
struct Assigned {
    paused: bool,
    interval: Interval,
}

/// Why `result` is refused, if it is; otherwise its monitor's interval.
fn check(
    assigned: &HashMap<MonitorId, Assigned>,
    result: &AgentResult,
    now: uptimefish_core::Timestamp,
) -> Result<Interval, RejectReason> {
    let monitor = match assigned.get(&result.monitor) {
        None => return Err(RejectReason::NotAssigned),
        Some(monitor) if monitor.paused => return Err(RejectReason::Paused),
        Some(monitor) => monitor,
    };
    result.check_times(now)?;
    Ok(monitor.interval)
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
