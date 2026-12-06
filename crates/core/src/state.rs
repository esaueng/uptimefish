//! The up/down state machine.
//!
//! A monitor goes down after `failure_threshold` consecutive failed checks and
//! comes back up on the first passing check. Only those two changes produce a
//! [`Transition`], and transitions are what open and close incidents and send
//! alerts. Confirming a failure from a second location happens before a result
//! reaches this machine, so it needs nothing here.

use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};

use crate::result::{Failure, Outcome};
use crate::time::Timestamp;

/// Current status of a monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// No conclusive result yet, since creation or resuming.
    Pending,
    Up,
    Down,
    Paused,
}

/// A status change worth acting on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Transition {
    /// The monitor went down. Open an incident and alert.
    Down { at: Timestamp, cause: Failure },
    /// The monitor came back up. Close the incident and alert.
    Recovered {
        at: Timestamp,
        down_since: Timestamp,
    },
}

/// What the machine remembers between checks. Small and copyable, so storage
/// can persist it after every result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorState {
    pub status: Status,
    /// Failed checks in a row. Reset by a passing check.
    pub consecutive_failures: u32,
    /// When the status last changed, if it has.
    pub since: Option<Timestamp>,
}

impl Default for MonitorState {
    fn default() -> Self {
        Self::new()
    }
}

impl MonitorState {
    pub const fn new() -> Self {
        Self {
            status: Status::Pending,
            consecutive_failures: 0,
            since: None,
        }
    }

    /// Applies one check outcome observed at `at`.
    ///
    /// Results that arrive while paused are ignored. A first passing check
    /// moves Pending to Up without a transition, so creating a monitor never
    /// sends a "recovered" alert.
    pub fn observe(
        &mut self,
        outcome: &Outcome,
        at: Timestamp,
        threshold: NonZeroU32,
    ) -> Option<Transition> {
        if self.status == Status::Paused {
            return None;
        }
        match outcome.failure() {
            None => {
                self.consecutive_failures = 0;
                match self.status {
                    Status::Down => {
                        let down_since = self.since.unwrap_or(at);
                        self.set(Status::Up, at);
                        Some(Transition::Recovered { at, down_since })
                    }
                    Status::Pending => {
                        self.set(Status::Up, at);
                        None
                    }
                    Status::Up | Status::Paused => None,
                }
            }
            Some(cause) => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                if self.status != Status::Down && self.consecutive_failures >= threshold.get() {
                    self.set(Status::Down, at);
                    Some(Transition::Down { at, cause })
                } else {
                    None
                }
            }
        }
    }

    /// Stops acting on results. An open incident stays open until resumed and
    /// checked again.
    pub fn pause(&mut self, at: Timestamp) {
        if self.status != Status::Paused {
            self.set(Status::Paused, at);
            self.consecutive_failures = 0;
        }
    }

    /// Starts acting on results again, from Pending.
    pub fn resume(&mut self, at: Timestamp) {
        if self.status == Status::Paused {
            self.set(Status::Pending, at);
        }
    }

    fn set(&mut self, status: Status, at: Timestamp) {
        self.status = status;
        self.since = Some(at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UP: Outcome = Outcome::Up { status: Some(200) };
    const DOWN: Outcome = Outcome::Down {
        failure: Failure::Timeout,
    };

    fn n(v: u32) -> NonZeroU32 {
        NonZeroU32::new(v).unwrap()
    }

    fn ts(ms: i64) -> Timestamp {
        Timestamp::from_unix_millis(ms)
    }

    #[test]
    fn first_success_is_silent() {
        let mut s = MonitorState::new();
        assert_eq!(s.observe(&UP, ts(1), n(1)), None);
        assert_eq!(s.status, Status::Up);
        assert_eq!(s.since, Some(ts(1)));
    }

    #[test]
    fn goes_down_after_threshold_and_alerts_once() {
        let mut s = MonitorState::new();
        s.observe(&UP, ts(0), n(3));
        assert_eq!(s.observe(&DOWN, ts(1), n(3)), None);
        assert_eq!(s.observe(&DOWN, ts(2), n(3)), None);
        assert_eq!(
            s.observe(&DOWN, ts(3), n(3)),
            Some(Transition::Down {
                at: ts(3),
                cause: Failure::Timeout
            })
        );
        assert_eq!(s.observe(&DOWN, ts(4), n(3)), None);
        assert_eq!(s.status, Status::Down);
        assert_eq!(s.since, Some(ts(3)));
    }

    #[test]
    fn a_success_resets_the_failure_count() {
        let mut s = MonitorState::new();
        s.observe(&DOWN, ts(1), n(2));
        s.observe(&UP, ts(2), n(2));
        assert_eq!(s.observe(&DOWN, ts(3), n(2)), None);
        assert_eq!(s.status, Status::Up);
    }

    #[test]
    fn pending_can_go_straight_down() {
        let mut s = MonitorState::new();
        assert!(matches!(
            s.observe(&DOWN, ts(1), n(1)),
            Some(Transition::Down { .. })
        ));
    }

    #[test]
    fn recovery_reports_the_outage_start() {
        let mut s = MonitorState::new();
        s.observe(&DOWN, ts(10), n(1));
        assert_eq!(
            s.observe(&UP, ts(70), n(1)),
            Some(Transition::Recovered {
                at: ts(70),
                down_since: ts(10)
            })
        );
        assert_eq!(s.status, Status::Up);
        assert_eq!(s.consecutive_failures, 0);
    }

    #[test]
    fn paused_ignores_results_and_resumes_pending() {
        let mut s = MonitorState::new();
        s.observe(&DOWN, ts(1), n(1));
        s.pause(ts(2));
        assert_eq!(s.observe(&UP, ts(3), n(1)), None);
        assert_eq!(s.observe(&DOWN, ts(4), n(1)), None);
        assert_eq!(s.status, Status::Paused);
        s.resume(ts(5));
        assert_eq!(s.status, Status::Pending);
        assert_eq!(s.observe(&UP, ts(6), n(1)), None);
        assert_eq!(s.status, Status::Up);
    }

    #[test]
    fn failure_count_saturates() {
        let mut s = MonitorState {
            status: Status::Down,
            consecutive_failures: u32::MAX,
            since: Some(ts(0)),
        };
        assert_eq!(s.observe(&DOWN, ts(1), n(1)), None);
        assert_eq!(s.consecutive_failures, u32::MAX);
    }
}
