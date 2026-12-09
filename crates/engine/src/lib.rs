//! Runs scheduled checks, tracks monitor state, raises incidents and sends alerts.
//!
//! The engine is the long-running part of a node. The server builds one with
//! [`Engine::new`], keeps an [`EngineHandle`] for the API, and calls
//! [`Engine::run`] until shutdown.
//!
//! # Scheduling
//!
//! Every monitor gets its own small task. An active check runs on the core
//! schedule grid, `phase + k * interval`, so a monitor keeps the same slots
//! across restarts and on every node. Checks share a semaphore of
//! [`EngineConfig::max_concurrent_checks`] permits. A monitor that falls behind,
//! because permits ran out or storage was slow, runs once and then moves to the
//! next slot after now: missed slots are skipped and counted, never burst.
//!
//! The API tells the engine about changes through the [`EngineHandle`]. A
//! changed monitor is reloaded from storage by its own task, so pausing,
//! resuming and editing take effect without a restart. Because one task owns
//! each monitor, its results, reloads and heartbeats are handled one at a
//! time and never race.
//!
//! # The per-result pipeline
//!
//! 1. Apply the [`CheckResult`](uptimefish_core::CheckResult) to a copy of
//!    the [`MonitorState`](uptimefish_core::MonitorState).
//! 2. On `Down`, open an incident; on `Recovered`, resolve the open one.
//!    Either way, storage saves the new state in the same transaction, and
//!    allows at most one open incident per monitor. The result is appended
//!    once that commits and the alert is handed off.
//! 3. Otherwise, store the result and the new state in one transaction.
//! 4. Notify, in the background.
//!
//! The state only advances in memory once its write commits. If the write
//! fails, nothing of the observation is stored and the monitor keeps its
//! previous state, so the next check produces the same change and the write
//! is retried. So the saved state always counts every stored failure and
//! everything the engine has counted. After a crash, the restarted engine
//! reads the saved state: a monitor that was down stays down without a
//! second incident or alert, and a recovery always finds the incident it
//! closes.
//!
//! Alerts go out after the write commits, so a crash between the two loses
//! that alert rather than sending it twice. Likewise, a crash between a
//! transition's commit and appending its result loses that result from the
//! history, never the state that counts it.
//!
//! # Heartbeats
//!
//! Heartbeat monitors are never checked. Their task sleeps until the deadline
//! from [`HeartbeatCheck::overdue_at`](uptimefish_core::HeartbeatCheck::overdue_at)
//! and then records a failed result, [`Failure::HeartbeatOverdue`], which
//! goes through the same pipeline. Each further interval without a ping
//! counts as one more failure, so `failure_threshold` means missed intervals.
//! [`EngineHandle::heartbeat`] moves the deadline and observes the monitor up
//! at once, so recovery needs no wait. A ping stored but never reported, for
//! example because the process stopped in between, is applied when the
//! monitor is loaded, if it is newer than the state's last failure and the
//! start of any open outage. If recording a ping fails, the task reloads the
//! monitor and applies the stored ping again. While a failed reload waits to be retried, the task runs nothing
//! else, so a pause it has not read yet cannot be ignored.
//!
//! # Notifications
//!
//! Each enabled channel linked to the monitor gets its own task, so a slow or
//! failing channel never holds up checks or other channels. A channel gets a
//! monitor's alerts in order, so "recovered" never overtakes a "down" that is
//! still being retried. Retryable errors
//! are retried with jittered exponential backoff, honouring `Retry-After`
//! ([`RetryPolicy`]). Every attempt is written to the delivery log. Email
//! channels count against [`Limits::monthly_alert_emails`](uptimefish_core::Limits::monthly_alert_emails);
//! over the limit, the delivery is skipped and logged as `email_limit`.
//! Status-page subscribers get down and recovery notices by email too, as
//! described in the `alert` module, counted against the same limit.
//!
//! # Maintenance windows
//!
//! While a maintenance window covers a monitor, its checks still run and
//! are stored, flagged as maintenance, but they skip steps 2 to 4: the
//! state does not move, no incident opens or resolves and nobody is
//! alerted. Uptime leaves those checks out. After the window, checks count
//! again: a monitor still failing goes down and alerts as usual, and one
//! that was down and came back during the window recovers on its first
//! check after it. The engine keeps the windows in memory, reloading them
//! every [`EngineConfig::maintenance_refresh`] and on
//! [`EngineHandle::maintenance_changed`]; when a window starts, the first
//! engine to notice emails the subscribers of the status pages it affects.
//!
//! # Shutdown
//!
//! When the token passed to [`Engine::run`] is cancelled, no new checks
//! start. Checks in flight finish and go through the pipeline, and pending
//! notifications keep trying, until [`EngineConfig::shutdown_grace`] runs
//! out; whatever is left then is dropped. State is written after every
//! result, so there is nothing else to flush.
//!
//! # Time
//!
//! Every timestamp the engine writes comes from its [`Clock`]. Use
//! [`MonotonicClock`]: it reads the wall clock once and then advances with
//! the monotonic clock, so a wall-clock step neither bursts nor stalls the
//! schedule.
//!
//! [`Failure::HeartbeatOverdue`]: uptimefish_core::Failure::HeartbeatOverdue

mod alert;
mod clock;
mod config;
mod engine;
mod handle;
mod lanes;
mod ledger;
mod maintenance;
mod monitor_task;
mod pipeline;
mod ports;
mod retry;
mod store;
mod windows;

pub use clock::{Clock, MonotonicClock, SystemClock};
pub use config::{ConfigError, EngineConfig, LimitsSource, Retention};
pub use engine::{Engine, EngineError};
pub use handle::{EngineHandle, EngineStats};
pub use ledger::{MAX_WINDOW, SETTLE, Throughput};
pub use retry::RetryPolicy;
pub use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests;
