//! The up/down state machine.
//!
//! A monitor goes down after `failure_threshold` consecutive failed checks and
//! comes back up on the first passing check. Only those two changes produce a
//! [`Transition`], and transitions are what open and close incidents and send
//! alerts. Every `Down` is followed by exactly one `Recovered`, even when the
//! monitor is paused and resumed in between. Confirming a failure from a second location happens before a result
//! reaches this machine, so it needs nothing here.

use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};

use crate::result::{Failure, Outcome};
use crate::time::Timestamp;

/// Current status of a monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// No conclusive result yet, since creation, resuming, or a change
    /// between a heartbeat and an active check.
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
    /// Start of the outage that has had its `Down` but not yet its
    /// `Recovered`. Survives pausing, so the incident can still be closed.
    #[serde(default)]
    pub outage_since: Option<Timestamp>,
    /// When the latest failed check was observed. While failures are still
    /// counted or an outage is open, it is the latest time any of them
    /// carried, so a clock stepping back never lowers it; the first failure
    /// after they were cleared starts afresh. Lets a result reported late,
    /// such as a heartbeat ping, tell whether it came after the failures
    /// counted. `None` in states saved before it existed.
    #[serde(default)]
    pub last_failure_at: Option<Timestamp>,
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
            outage_since: None,
            last_failure_at: None,
        }
    }

    /// Applies one check outcome observed at `at`.
    ///
    /// Results that arrive while paused are ignored. A first passing check
    /// moves Pending to Up without a transition, so creating a monitor never
    /// sends a "recovered" alert. After resuming a monitor that was down, the
    /// first pass emits `Recovered` for that outage, and failing again emits
    /// no second `Down`.
    pub fn observe(
        &mut self,
        outcome: &Outcome,
        at: Timestamp,
        threshold: NonZeroU32,
    ) -> Option<Transition> {
        if self.status == Status::Paused {
            return None;
        }
        self.backfill_outage(at);
        match outcome.failure() {
            None => {
                self.consecutive_failures = 0;
                if let Some(down_since) = self.outage_since.take() {
                    self.set(Status::Up, at);
                    Some(Transition::Recovered { at, down_since })
                } else {
                    if self.status != Status::Up {
                        self.set(Status::Up, at);
                    }
                    None
                }
            }
            Some(cause) => {
                // Within failures still to be cleared, never moves back, even
                // if the observer's clock does, so a late report can always
                // tell it came before them. Once a pass has cleared them,
                // older times no longer count.
                let uncleared = self.consecutive_failures > 0 || self.outage_since.is_some();
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                self.last_failure_at = if uncleared {
                    self.last_failure_at.max(Some(at))
                } else {
                    Some(at)
                };
                if self.status == Status::Down || self.consecutive_failures < threshold.get() {
                    return None;
                }
                self.set(Status::Down, at);
                if self.outage_since.is_some() {
                    // The outage from before a pause, already alerted.
                    return None;
                }
                self.outage_since = Some(at);
                Some(Transition::Down { at, cause })
            }
        }
    }

    /// Stops acting on results. An open outage stays open until the monitor is
    /// resumed and passes a check.
    pub fn pause(&mut self, at: Timestamp) {
        if self.status != Status::Paused {
            self.backfill_outage(at);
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

    /// Starts counting afresh, as for a new monitor, when the monitor
    /// changes between a heartbeat and an active check: the failures
    /// counted so far, and the time of the latest, were the old check's
    /// and say nothing about the new one. An open outage stays open, as
    /// across a pause, so the new check's first pass still closes its
    /// incident, and failing alerts no second time.
    ///
    /// `paused` is whether the new settings are paused. A monitor paused
    /// by the same change is paused here too. One resumed by it stays
    /// paused, for the engine to resume as it does any monitor, so a
    /// heartbeat's deadline counts from then. Any other is Pending.
    pub fn start_over(&mut self, at: Timestamp, paused: bool) {
        self.backfill_outage(at);
        self.consecutive_failures = 0;
        self.last_failure_at = None;
        if paused {
            self.pause(at);
        } else if self.status != Status::Paused {
            self.set(Status::Pending, at);
        }
    }

    /// A Down state saved before `outage_since` existed, or built by hand,
    /// dates its outage from `since`, so the outage is still closed later.
    fn backfill_outage(&mut self, at: Timestamp) {
        if self.status == Status::Down && self.outage_since.is_none() {
            self.outage_since = Some(self.since.unwrap_or(at));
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
        assert!(matches!(
            s.observe(&UP, ts(6), n(1)),
            Some(Transition::Recovered { .. })
        ));
        assert_eq!(s.status, Status::Up);

        // Never down: resuming then passing is silent.
        let mut s = MonitorState::new();
        s.pause(ts(1));
        s.resume(ts(2));
        assert_eq!(s.observe(&UP, ts(3), n(1)), None);
        assert_eq!(s.status, Status::Up);
    }

    #[test]
    fn failure_count_saturates() {
        let mut s = MonitorState {
            status: Status::Down,
            consecutive_failures: u32::MAX,
            since: Some(ts(0)),
            outage_since: Some(ts(0)),
            last_failure_at: Some(ts(0)),
        };
        assert_eq!(s.observe(&DOWN, ts(1), n(1)), None);
        assert_eq!(s.consecutive_failures, u32::MAX);
    }

    #[test]
    fn resuming_after_an_outage_recovers_it() {
        let mut s = MonitorState::new();
        s.observe(&DOWN, ts(1), n(1));
        s.pause(ts(2));
        s.resume(ts(3));
        assert_eq!(
            s.observe(&UP, ts(4), n(1)),
            Some(Transition::Recovered {
                at: ts(4),
                down_since: ts(1)
            })
        );
        assert_eq!(s.status, Status::Up);
        assert_eq!(s.outage_since, None);
    }

    #[test]
    fn resuming_into_the_same_outage_does_not_alert_twice() {
        let mut s = MonitorState::new();
        s.observe(&DOWN, ts(1), n(1));
        s.pause(ts(2));
        s.resume(ts(3));
        assert_eq!(s.observe(&DOWN, ts(4), n(1)), None);
        assert_eq!(s.status, Status::Down);
        assert_eq!(
            s.observe(&UP, ts(5), n(1)),
            Some(Transition::Recovered {
                at: ts(5),
                down_since: ts(1)
            })
        );
    }

    #[test]
    fn failures_record_when_they_were_observed() {
        let mut s = MonitorState::new();
        s.observe(&DOWN, ts(1), n(3));
        s.observe(&DOWN, ts(2), n(3));
        assert_eq!(s.last_failure_at, Some(ts(2)));
        // Passing keeps it; paused results are ignored.
        s.observe(&UP, ts(3), n(3));
        assert_eq!(s.last_failure_at, Some(ts(2)));
        s.pause(ts(4));
        s.observe(&DOWN, ts(5), n(3));
        assert_eq!(s.last_failure_at, Some(ts(2)));
    }

    #[test]
    fn the_last_failure_time_never_moves_back() {
        let mut s = MonitorState::new();
        s.observe(&DOWN, ts(10), n(3));
        // An observer whose clock stepped back still counts the failure.
        s.observe(&DOWN, ts(4), n(3));
        assert_eq!(s.consecutive_failures, 2);
        assert_eq!(s.last_failure_at, Some(ts(10)));
        // Nor within an open outage, across a pause.
        s.observe(&DOWN, ts(11), n(3));
        s.pause(ts(12));
        s.resume(ts(13));
        s.observe(&DOWN, ts(5), n(3));
        assert_eq!(s.last_failure_at, Some(ts(11)));
        // Once a pass clears them, the next failure starts afresh.
        s.observe(&UP, ts(6), n(3));
        s.observe(&DOWN, ts(7), n(3));
        assert_eq!(s.last_failure_at, Some(ts(7)));
    }

    #[test]
    fn starting_over_forgets_the_failures_counted() {
        let mut s = MonitorState::new();
        s.observe(&UP, ts(1), n(3));
        s.observe(&DOWN, ts(2), n(3));
        s.observe(&DOWN, ts(3), n(3));
        s.start_over(ts(4), false);
        assert_eq!(
            s,
            MonitorState {
                status: Status::Pending,
                consecutive_failures: 0,
                since: Some(ts(4)),
                outage_since: None,
                last_failure_at: None,
            }
        );
        // The count starts again from the first failure after it.
        assert_eq!(s.observe(&DOWN, ts(5), n(3)), None);
        assert_eq!(s.observe(&DOWN, ts(6), n(3)), None);
        assert_eq!(s.consecutive_failures, 2);
        assert_eq!(s.last_failure_at, Some(ts(6)));
    }

    #[test]
    fn starting_over_keeps_an_open_outage() {
        let mut s = MonitorState::new();
        s.observe(&DOWN, ts(1), n(1));
        s.start_over(ts(2), false);
        assert_eq!(s.status, Status::Pending);
        assert_eq!(s.outage_since, Some(ts(1)));
        assert_eq!(s.last_failure_at, None);
        // Failing again alerts no second time; the first pass recovers it.
        assert_eq!(s.observe(&DOWN, ts(3), n(1)), None);
        assert_eq!(s.status, Status::Down);
        assert_eq!(
            s.observe(&UP, ts(4), n(1)),
            Some(Transition::Recovered {
                at: ts(4),
                down_since: ts(1)
            })
        );

        // A Down state saved before `outage_since` existed keeps its outage
        // too, dated from `since`.
        let legacy = r#"{"status":"down","consecutive_failures":4,"since":5}"#;
        let mut s: MonitorState = serde_json::from_str(legacy).unwrap();
        s.start_over(ts(6), false);
        assert_eq!(s.outage_since, Some(ts(5)));
        assert_eq!(
            s.observe(&UP, ts(7), n(1)),
            Some(Transition::Recovered {
                at: ts(7),
                down_since: ts(5)
            })
        );
    }

    #[test]
    fn starting_over_follows_the_new_paused_setting() {
        // Paused by the same change: paused, its outage kept.
        let mut s = MonitorState::new();
        s.observe(&DOWN, ts(1), n(1));
        s.start_over(ts(2), true);
        assert_eq!(s.status, Status::Paused);
        assert_eq!(s.since, Some(ts(2)));
        assert_eq!(s.outage_since, Some(ts(1)));
        s.resume(ts(3));
        assert_eq!(s.observe(&DOWN, ts(4), n(1)), None);

        // Already paused and staying so.
        let mut s = MonitorState::new();
        s.observe(&DOWN, ts(1), n(3));
        s.pause(ts(2));
        s.start_over(ts(3), true);
        assert_eq!(s.status, Status::Paused);
        assert_eq!(s.since, Some(ts(2)));
        assert_eq!(s.last_failure_at, None);

        // Resumed by the change: still paused, for the engine to resume.
        s.start_over(ts(4), false);
        assert_eq!(s.status, Status::Paused);
        s.resume(ts(5));
        assert_eq!(s.status, Status::Pending);
    }

    #[test]
    fn state_without_outage_field_still_loads() {
        let s: MonitorState =
            serde_json::from_str(r#"{"status":"up","consecutive_failures":0,"since":5}"#).unwrap();
        assert_eq!(s.outage_since, None);
        assert_eq!(s.last_failure_at, None);

        let mut s: MonitorState =
            serde_json::from_str(r#"{"status":"down","consecutive_failures":4,"since":5}"#)
                .unwrap();
        assert_eq!(s.observe(&DOWN, ts(6), n(1)), None);
        assert_eq!(
            s.observe(&UP, ts(7), n(1)),
            Some(Transition::Recovered {
                at: ts(7),
                down_since: ts(5)
            })
        );

        // Paused and resumed before its first check: still one Recovered.
        let legacy = r#"{"status":"down","consecutive_failures":4,"since":5}"#;
        let mut s: MonitorState = serde_json::from_str(legacy).unwrap();
        s.pause(ts(6));
        s.resume(ts(7));
        assert_eq!(s.observe(&DOWN, ts(8), n(1)), None);
        assert_eq!(
            s.observe(&UP, ts(9), n(1)),
            Some(Transition::Recovered {
                at: ts(9),
                down_since: ts(5)
            })
        );
        let mut s: MonitorState = serde_json::from_str(legacy).unwrap();
        s.pause(ts(6));
        s.resume(ts(7));
        assert!(matches!(
            s.observe(&UP, ts(8), n(1)),
            Some(Transition::Recovered { down_since, .. }) if down_since == ts(5)
        ));
    }
}
