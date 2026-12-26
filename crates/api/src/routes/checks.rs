//! Checking a monitor now, for a person who does not want to wait for its
//! next scheduled check.
//!
//! The engine runs the check and stores its result like any other's (see
//! [`MonitorEvents::check_now`](crate::MonitorEvents::check_now)). Each
//! monitor may be asked for only so often, whoever asks, so the button
//! cannot be used to hammer a target.

use std::collections::HashMap;
use std::task::{Context, Poll, Waker};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use uptimefish_core::{Check, CheckResult, MonitorId};
use uptimefish_storage::{MonitorRecord, Role};

use super::dashboard::MAX_BULK;
use crate::auth::{Admin, CurrentUser, RequireRole};
use crate::error::ApiError;
use crate::extract::Path;
use crate::state::ApiState;

/// What became of a check asked for with [`check_now`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckNow {
    /// It ran, and its result has been stored and applied: the monitor's
    /// results, state and incidents reflect it, unless storage failed.
    Finished(CheckResult),
    /// It was not finished within
    /// [`ApiConfig::check_now_timeout`](crate::ApiConfig::check_now_timeout).
    /// It goes on without anyone waiting, and its result will be among the
    /// monitor's results.
    Running,
}

/// `POST /monitors/{id}/check`: 200 with the result, or 202 while it is
/// still running.
pub(super) async fn check(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    Ok(match check_now(&state, &current, MonitorId(id)).await? {
        CheckNow::Finished(result) => axum::Json(result).into_response(),
        CheckNow::Running => (
            StatusCode::ACCEPTED,
            axum::Json(json!({ "status": "running" })),
        )
            .into_response(),
    })
}

/// Checks a monitor now for an owner or admin, and waits for the result for
/// at most [`ApiConfig::check_now_timeout`](crate::ApiConfig::check_now_timeout).
///
/// 409 for a monitor that is not checked here: a heartbeat
/// (`heartbeat_monitor`), one its agent runs (`runs_on_agent`), or a paused
/// one (`monitor_paused`). 429 when the monitor was asked for too often. 503
/// `check_not_run` when the engine did not run it, as when none runs on this
/// server.
pub async fn check_now(
    state: &ApiState,
    current: &CurrentUser,
    id: MonitorId,
) -> Result<CheckNow, ApiError> {
    current.require(Role::Admin)?;
    let record = state.storage().monitor(current.account(), id).await?;
    checked_here(&record)?;
    let limiter = &state.limiters().check_now;
    limiter
        .take(&id.get(), state.now())
        .map_err(ApiError::rate_limited)?;
    let timeout = state.config().check_now_timeout;
    match tokio::time::timeout(timeout, state.events().check_now(id)).await {
        Ok(Some(result)) => Ok(CheckNow::Finished(result)),
        Ok(None) => {
            // Nothing reached the target, so nothing counts against it.
            limiter.refund(&id.get());
            Err(not_run())
        }
        Err(_) => Ok(CheckNow::Running),
    }
}

/// Asks for a check of each of `ids` now, for an owner or admin, without
/// waiting for the results. Returns how many were asked for.
///
/// Every monitor must be in the caller's account, or none is checked (404).
/// Those that are not checked here (see [`check_now`]) or were asked for too
/// often are skipped. 503 `check_not_run` when the engine turned down every
/// one it was asked for, as when none runs on this server; 422 for more than
/// 1000 monitors.
pub async fn request_checks(
    state: &ApiState,
    current: &CurrentUser,
    ids: &[MonitorId],
) -> Result<usize, ApiError> {
    current.require(Role::Admin)?;
    let mut ids = ids.to_vec();
    ids.sort();
    ids.dedup();
    if ids.len() > MAX_BULK {
        return Err(ApiError::invalid(format!(
            "at most {MAX_BULK} monitors at once"
        )));
    }
    let mut owned: HashMap<MonitorId, MonitorRecord> = state
        .storage()
        .monitors(current.account())
        .await?
        .into_iter()
        .map(|record| (record.monitor.id, record))
        .collect();
    let records = ids
        .iter()
        .map(|id| owned.remove(id).ok_or_else(ApiError::not_found))
        .collect::<Result<Vec<_>, _>>()?;

    let limiter = &state.limiters().check_now;
    let now = state.now();
    let (mut asked, mut refused) = (0, false);
    for record in records {
        let id = record.monitor.id;
        if checked_here(&record).is_err() || limiter.take(&id.get(), now).is_err() {
            continue;
        }
        // The call itself asks. Polling once only tells whether it was
        // turned down there and then, so that a server without an engine
        // does not claim to have started anything.
        let mut check = state.events().check_now(id);
        match check.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(None) => {
                limiter.refund(&id.get());
                refused = true;
            }
            Poll::Ready(Some(_)) | Poll::Pending => asked += 1,
        }
    }
    if asked == 0 && refused {
        return Err(not_run());
    }
    Ok(asked)
}

/// 409 unless this server's engine checks the monitor. What resuming a
/// monitor would not change is told before a pause.
fn checked_here(record: &MonitorRecord) -> Result<(), ApiError> {
    let monitor = &record.monitor;
    if matches!(monitor.check, Check::Heartbeat(_)) {
        return Err(ApiError::conflict(
            "heartbeat_monitor",
            "a heartbeat monitor cannot be checked: it waits for pings",
        ));
    }
    if record.location.is_some() {
        return Err(ApiError::conflict(
            "runs_on_agent",
            "this monitor runs on an agent, so it cannot be checked from here",
        ));
    }
    if monitor.paused {
        return Err(ApiError::conflict(
            "monitor_paused",
            "this monitor is paused; resume it to check it",
        ));
    }
    Ok(())
}

fn not_run() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "check_not_run",
        "the check was not run: this server is starting, on standby or unable to run this type \
         of check; try again shortly",
    )
}
