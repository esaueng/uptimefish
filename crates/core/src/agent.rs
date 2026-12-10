//! The push-agent wire contract, shared by the server and the agent.
//!
//! An agent (see [`LocationKind::Agent`](crate::LocationKind::Agent)) talks
//! to the server over two JSON endpoints, authenticated with an agent token
//! sent as `Authorization: Bearer uwa_...`:
//!
//! - `GET /api/v1/agent/config` answers an [`AgentConfig`]: the monitors
//!   assigned to the agent, with everything needed to run them. It carries
//!   an `ETag`, and `If-None-Match` with it answers `304 Not Modified`.
//! - `POST /api/v1/agent/results` takes a [`ResultBatch`], optionally gzip
//!   compressed (`Content-Encoding: gzip`), and answers a [`BatchReply`].
//!
//! The types here are those bodies, so the two sides cannot drift apart,
//! and the rules the server applies to a batch, so the agent can apply them
//! first. The limits are part of the contract: the server refuses anything
//! beyond them.
//!
//! Batches go one at a time, in order. An agent puts results in batches
//! oldest first and sends no new batch until the previous one has been
//! answered `200`, or refused with a `4xx` other than `429`; after a `429`,
//! a `5xx` or a lost reply it sends that same batch again, same
//! [`ResultBatch::batch_id`] and results, before anything newer. The server
//! applies each monitor's results in time order, and keeps a result older
//! than one it has already applied to the monitor as history only, leaving
//! the monitor's state alone. So a batch sent out of order, or skipped
//! past, can leave failures uncounted and an outage never opened.
//!
//! The agent also decides what it may reach. The server's list says what to
//! check, never what is allowed: the agent checks each target against its
//! own local address policy before connecting.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::id::{LocationId, MonitorId};
use crate::monitor::{MAX_TIMEOUT, Monitor};
use crate::result::{CheckResult, Outcome};
use crate::schedule::Interval;
use crate::time::{Timestamp, millis};

/// The prefix of every agent token. User API tokens start with `uw_`, so
/// the two are never mistaken for each other, by people, secret scanners
/// or the server.
pub const AGENT_TOKEN_PREFIX: &str = "uwa_";
/// Most private ranges an agent's `allow_cidrs` may list. The agent and
/// the dashboard's install command both hold to it.
pub const MAX_ALLOW_CIDRS: usize = 256;
/// Most results in one batch.
pub const MAX_BATCH_RESULTS: usize = 1000;
/// Largest batch body as sent, in bytes, compressed or not.
pub const MAX_BATCH_BODY_BYTES: usize = 256 * 1024;
/// Largest batch body after decompression, in bytes.
pub const MAX_BATCH_JSON_BYTES: usize = 1024 * 1024;
/// Longest batch id, in bytes.
pub const MAX_BATCH_ID_BYTES: usize = 64;
/// A result may start at most this long before the server receives it.
pub const MAX_RESULT_AGE: Duration = Duration::from_secs(3600);
/// A result may start at most this long after the server receives it, to
/// allow for clock skew.
pub const MAX_RESULT_LEAD: Duration = Duration::from_secs(300);
/// Longest elapsed time a result may report: twice the longest timeout.
pub const MAX_RESULT_ELAPSED: Duration = Duration::from_secs(2 * MAX_TIMEOUT.as_secs());
/// An agent is offline after this many of its shortest monitor interval
/// without contact...
pub const OFFLINE_INTERVALS: u32 = 3;
/// ...but never sooner than this. An agent should contact the server at
/// least every minute, for example by fetching its configuration, so an
/// agent with only long intervals still shows as online.
pub const OFFLINE_FLOOR: Duration = Duration::from_secs(120);

/// `GET /api/v1/agent/config`: what the agent should run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentConfig {
    pub agent: AgentInfo,
    /// The monitors assigned to the agent that are not paused, by id. Run
    /// each on the schedule grid,
    /// [`first_due`](crate::schedule::first_due) and
    /// [`next_due`](crate::schedule::next_due), so checks land in the same
    /// slots as a node's would.
    pub monitors: Vec<Monitor>,
}

/// Who the agent is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInfo {
    /// The agent's location id, which its results are stored under.
    pub id: LocationId,
    pub name: String,
}

/// `POST /api/v1/agent/results`: one batch of results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultBatch {
    /// Chosen by the agent, unique among its batches: 1 to 64 ASCII letters,
    /// digits, `-`, `_`, `.` or `:`, such as a UUID. The server remembers it
    /// for a day, so sending the same batch again, after a lost reply, never
    /// counts its results twice.
    pub batch_id: String,
    /// At most [`MAX_BATCH_RESULTS`], in any order.
    pub results: Vec<AgentResult>,
}

/// One check result from an agent. The server records it under the
/// agent's location.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentResult {
    pub monitor: MonitorId,
    pub started_at: Timestamp,
    /// Milliseconds, at most [`MAX_RESULT_ELAPSED`].
    #[serde(with = "millis")]
    pub elapsed: Duration,
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_days_remaining: Option<u32>,
}

impl AgentResult {
    /// The result as the agent's checker produced it, minus its location.
    pub fn from_result(result: &CheckResult) -> Self {
        Self {
            monitor: result.monitor,
            started_at: result.started_at,
            elapsed: result.elapsed,
            outcome: result.outcome.clone(),
            tls_days_remaining: result.tls_days_remaining,
        }
    }

    /// The result as stored, recorded at `location`.
    pub fn into_result(self, location: LocationId) -> CheckResult {
        CheckResult {
            monitor: self.monitor,
            location,
            started_at: self.started_at,
            elapsed: self.elapsed,
            outcome: self.outcome,
            tls_days_remaining: self.tls_days_remaining,
        }
    }

    /// Whether the server would take this result's times when it receives
    /// it at `now`. Assignment is checked by the server alone.
    pub fn check_times(&self, now: Timestamp) -> Result<(), RejectReason> {
        if self.elapsed > MAX_RESULT_ELAPSED {
            return Err(RejectReason::InvalidElapsed);
        }
        if self.started_at > now.saturating_add(MAX_RESULT_LEAD) {
            return Err(RejectReason::InFuture);
        }
        if now
            .duration_since(self.started_at)
            .is_some_and(|age| age > MAX_RESULT_AGE)
        {
            return Err(RejectReason::TooOld);
        }
        Ok(())
    }
}

/// The reply to a batch.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BatchReply {
    /// Results taken. They are applied in the background.
    pub accepted: u32,
    /// `true` when this batch id was received before: nothing in it was
    /// taken again, and the agent should treat the batch as delivered.
    pub duplicate: bool,
    /// Results refused, each for good: sending them again cannot succeed.
    pub rejected: Vec<Rejected>,
}

/// A result the server refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rejected {
    /// Its position in the batch's `results`, from 0.
    pub index: u32,
    pub monitor: MonitorId,
    pub reason: RejectReason,
}

/// Why one result was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RejectReason {
    /// The monitor is not assigned to this agent, or does not exist. A
    /// monitor of another account answers the same.
    NotAssigned,
    /// The monitor is paused.
    Paused,
    /// It started more than [`MAX_RESULT_AGE`] before it arrived.
    TooOld,
    /// It started more than [`MAX_RESULT_LEAD`] after it arrived.
    InFuture,
    /// Its elapsed time is longer than [`MAX_RESULT_ELAPSED`].
    InvalidElapsed,
}

/// Whether `id` can be a batch id: 1 to [`MAX_BATCH_ID_BYTES`] ASCII
/// letters, digits, `-`, `_`, `.` or `:`.
pub fn valid_batch_id(id: &str) -> bool {
    (1..=MAX_BATCH_ID_BYTES).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

/// Whether an agent is reaching the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    /// It has never made an authenticated call.
    NeverSeen,
    Online,
    /// Silent for longer than [`offline_after`] allows.
    Offline,
}

/// How long an agent may go without contacting the server before it counts
/// as offline: [`OFFLINE_INTERVALS`] of its shortest active monitor's
/// interval, and at least [`OFFLINE_FLOOR`]. An agent with no active
/// monitors gets the floor.
pub fn offline_after(shortest: Option<Interval>) -> Duration {
    shortest
        .map_or(Duration::ZERO, |interval| {
            interval.duration() * OFFLINE_INTERVALS
        })
        .max(OFFLINE_FLOOR)
}

/// An agent's status at `now`, given when it last made an authenticated
/// call and its shortest active monitor interval.
pub fn agent_status(
    last_seen: Option<Timestamp>,
    shortest: Option<Interval>,
    now: Timestamp,
) -> AgentStatus {
    let Some(seen) = last_seen else {
        return AgentStatus::NeverSeen;
    };
    // A last contact in the future, after a clock step, counts as now.
    let silent = now.duration_since(seen).unwrap_or_default();
    if silent > offline_after(shortest) {
        AgentStatus::Offline
    } else {
        AgentStatus::Online
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::location::AGENT_LOCATION_MIN;
    use crate::result::Failure;

    fn ts(ms: i64) -> Timestamp {
        Timestamp::from_unix_millis(ms)
    }

    fn result(started_at: i64, elapsed_ms: u64) -> AgentResult {
        AgentResult {
            monitor: MonitorId(3),
            started_at: ts(started_at),
            elapsed: Duration::from_millis(elapsed_ms),
            outcome: Outcome::Down {
                failure: Failure::Timeout,
            },
            tls_days_remaining: None,
        }
    }

    #[test]
    fn batch_wire_form_is_stable() {
        let batch = ResultBatch {
            batch_id: "b-1".into(),
            results: vec![AgentResult {
                tls_days_remaining: Some(30),
                outcome: Outcome::Up { status: Some(200) },
                ..result(1_000, 250)
            }],
        };
        let value = serde_json::to_value(&batch).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"batch_id": "b-1", "results": [{
                "monitor": 3, "started_at": 1000, "elapsed": 250,
                "outcome": {"state": "up", "status": 200}, "tls_days_remaining": 30
            }]})
        );
        assert_eq!(serde_json::from_value::<ResultBatch>(value).unwrap(), batch);
        let reply = BatchReply {
            accepted: 1,
            duplicate: false,
            rejected: vec![Rejected {
                index: 2,
                monitor: MonitorId(9),
                reason: RejectReason::NotAssigned,
            }],
        };
        assert_eq!(
            serde_json::to_value(&reply).unwrap(),
            serde_json::json!({"accepted": 1, "duplicate": false, "rejected": [
                {"index": 2, "monitor": 9, "reason": "not_assigned"}
            ]})
        );
    }

    #[test]
    fn result_round_trips_through_a_check_result() {
        let sent = result(5, 10);
        let stored = sent.clone().into_result(LocationId(AGENT_LOCATION_MIN));
        assert_eq!(stored.location, LocationId(AGENT_LOCATION_MIN));
        assert_eq!(AgentResult::from_result(&stored), sent);
    }

    #[test]
    fn time_window() {
        let now = 10 * 3_600_000;
        assert_eq!(result(now, 0).check_times(ts(now)), Ok(()));
        assert_eq!(result(now + 300_000, 0).check_times(ts(now)), Ok(()));
        assert_eq!(
            result(now + 300_001, 0).check_times(ts(now)),
            Err(RejectReason::InFuture)
        );
        assert_eq!(result(now - 3_600_000, 0).check_times(ts(now)), Ok(()));
        assert_eq!(
            result(now - 3_600_001, 0).check_times(ts(now)),
            Err(RejectReason::TooOld)
        );
        assert_eq!(result(now, 120_000).check_times(ts(now)), Ok(()));
        assert_eq!(
            result(now, 120_001).check_times(ts(now)),
            Err(RejectReason::InvalidElapsed)
        );
    }

    #[test]
    fn batch_ids() {
        assert!(valid_batch_id("0f8e6a52-3c1b-4b7e-9d2f-6a4b8c0d1e2f"));
        assert!(valid_batch_id("host:42.7_a"));
        assert!(valid_batch_id(&"a".repeat(64)));
        assert!(!valid_batch_id(""));
        assert!(!valid_batch_id(&"a".repeat(65)));
        assert!(!valid_batch_id("with space"));
        assert!(!valid_batch_id("é"));
    }

    #[test]
    fn offline_after_three_intervals_with_a_floor() {
        let secs = |s| Interval::from_secs(s).unwrap();
        assert_eq!(offline_after(None), OFFLINE_FLOOR);
        assert_eq!(offline_after(Some(secs(20))), OFFLINE_FLOOR);
        assert_eq!(offline_after(Some(secs(60))), Duration::from_secs(180));
        assert_eq!(offline_after(Some(secs(300))), Duration::from_secs(900));

        let minute = Some(secs(60));
        assert_eq!(agent_status(None, minute, ts(0)), AgentStatus::NeverSeen);
        assert_eq!(
            agent_status(Some(ts(0)), minute, ts(180_000)),
            AgentStatus::Online
        );
        assert_eq!(
            agent_status(Some(ts(0)), minute, ts(180_001)),
            AgentStatus::Offline
        );
        assert_eq!(
            agent_status(Some(ts(5_000)), minute, ts(0)),
            AgentStatus::Online,
            "a contact in the future counts as now"
        );
    }
}
