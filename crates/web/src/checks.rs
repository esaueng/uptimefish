//! "Check now": running a monitor's check on demand, and saying how it went.

use uptimefish_api::ApiError;
use uptimefish_api::actions::{self, CheckNow};
use uptimefish_core::{CheckResult, MonitorId, Outcome};
use uptimefish_storage::MonitorRecord;

use crate::auth::SignedIn;
use crate::error::headline;
use crate::format;
use crate::notice::{Kind, Notice};
use crate::state::WebState;

/// Whether this server can check it on demand, so the page offers to: not
/// while it is paused, not for a heartbeat, which its job sends, and not
/// for one an agent runs, which asks for its work in its own time.
pub(crate) fn can_check(record: &MonitorRecord) -> bool {
    !record.monitor.paused && record.monitor.check.is_active() && record.location.is_none()
}

/// Checks one monitor and waits for the result, for as long as the API
/// does.
pub(crate) async fn check(
    state: &WebState,
    user: &SignedIn,
    record: &MonitorRecord,
) -> Result<Notice, ApiError> {
    let name = &record.monitor.name;
    match actions::check_now(state.api(), user, record.monitor.id).await {
        Ok(CheckNow::Finished(result)) => Ok(finished(name, &result)),
        Ok(CheckNow::Running) => Ok(Notice::info(format!(
            "{name} is taking its time. The result shows up here once it is in."
        ))),
        // Nothing went wrong: the last result is seconds old.
        Err(error) if error.code() == "rate_limited" => Ok(Notice::info(format!(
            "{name} was checked a moment ago. Try again in a few seconds."
        ))),
        Err(error) => Err(error),
    }
}

/// What a finished check found.
fn finished(name: &str, result: &CheckResult) -> Notice {
    let took = format::millis(result.elapsed);
    match (&result.outcome, result.outcome.failure()) {
        (_, Some(failure)) => Notice::new(
            Kind::Bad,
            format!(
                "{name} failed its check: {}.",
                headline(&failure.to_string())
            ),
        ),
        (Outcome::Up { status: Some(code) }, None) => {
            Notice::good(format!("{name} is up: HTTP {code} in {took}."))
        }
        _ => Notice::good(format!("{name} is up: answered in {took}.")),
    }
}

/// Starts checks of several monitors and does not wait for them.
pub(crate) async fn request(
    state: &WebState,
    user: &SignedIn,
    monitors: &[MonitorId],
) -> Result<Notice, ApiError> {
    let started = actions::request_checks(state.api(), user, monitors).await?;
    Ok(requested(started, monitors.len()))
}

/// Starts checks of monitors that were just added, changed or resumed, in a
/// task of its own: it can neither delay nor fail what was saved, and
/// without it they are still checked at their next turn.
pub(crate) fn soon(state: &WebState, user: &SignedIn, monitors: Vec<MonitorId>) {
    let (state, user) = (state.clone(), user.clone());
    tokio::spawn(async move {
        if let Err(error) = actions::request_checks(state.api(), &user, &monitors).await {
            tracing::warn!(%error, "could not check saved monitors at once");
        }
    });
}

/// How many of the chosen monitors are being checked.
fn requested(started: usize, chosen: usize) -> Notice {
    let monitors = |n: usize| if n == 1 { "monitor" } else { "monitors" };
    match started {
        0 => Notice::info(
            "None of them can be checked from here right now: they are paused, were checked a moment \
             ago, are checked by an agent, or report in by themselves.",
        ),
        n if n == chosen => Notice::info(format!("Checking {n} {}.", monitors(n))),
        n => Notice::info(format!(
            "Checking {n} of {chosen} monitors. The others are paused, were checked a moment ago, \
             are checked by an agent, or report in by themselves."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_say_what_was_left_out() {
        let words = |started, chosen| requested(started, chosen).message;
        assert_eq!(words(1, 1), "Checking 1 monitor.");
        assert_eq!(words(4, 4), "Checking 4 monitors.");
        assert!(words(2, 4).starts_with("Checking 2 of 4 monitors. The others are paused"));
        assert!(words(0, 1).starts_with("None of them can be checked from here right now"));
    }
}
