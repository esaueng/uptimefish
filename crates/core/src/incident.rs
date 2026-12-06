//! Incidents: one outage of one monitor, from going down to recovering.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::id::MonitorId;
use crate::result::Failure;
use crate::state::Transition;
use crate::time::Timestamp;

/// An outage. Storage assigns its id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Incident {
    pub monitor: MonitorId,
    pub started_at: Timestamp,
    pub resolved_at: Option<Timestamp>,
    /// The failure that took the monitor down.
    pub cause: Failure,
}

impl Incident {
    /// The incident a [`Transition::Down`] opens, or `None` for other transitions.
    pub fn opened_by(monitor: MonitorId, transition: &Transition) -> Option<Self> {
        match *transition {
            Transition::Down { at, cause } => Some(Self {
                monitor,
                started_at: at,
                resolved_at: None,
                cause,
            }),
            Transition::Recovered { .. } => None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.resolved_at.is_none()
    }

    /// Closes the incident. Returns `false`, changing nothing, if it was
    /// already closed or `at` is before it started.
    pub fn resolve(&mut self, at: Timestamp) -> bool {
        if !self.is_open() || at < self.started_at {
            return false;
        }
        self.resolved_at = Some(at);
        true
    }

    /// How long the outage lasted, or has lasted so far at `now`.
    pub fn duration(&self, now: Timestamp) -> Duration {
        self.resolved_at
            .unwrap_or(now)
            .duration_since(self.started_at)
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(ms: i64) -> Timestamp {
        Timestamp::from_unix_millis(ms)
    }

    #[test]
    fn lifecycle() {
        let down = Transition::Down {
            at: ts(1_000),
            cause: Failure::Connect,
        };
        let mut incident = Incident::opened_by(MonitorId(5), &down).unwrap();
        assert!(incident.is_open());
        assert_eq!(incident.duration(ts(4_000)), Duration::from_secs(3));
        assert!(!incident.resolve(ts(500)));
        assert!(incident.resolve(ts(61_000)));
        assert!(!incident.resolve(ts(62_000)));
        assert_eq!(incident.resolved_at, Some(ts(61_000)));
        assert_eq!(incident.duration(ts(999_999)), Duration::from_secs(60));
    }

    #[test]
    fn recovery_opens_nothing() {
        let up = Transition::Recovered {
            at: ts(2),
            down_since: ts(1),
        };
        assert_eq!(Incident::opened_by(MonitorId(1), &up), None);
    }
}
