//! Where the agent's timestamps come from.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use uptimefish_core::Timestamp;

/// The current time, for the schedule and for results' `started_at`.
pub trait Clock: Send + Sync + 'static {
    fn now(&self) -> Timestamp;

    /// The real time that passes while this clock advances by `span`. The
    /// same for any real clock; a test clock may run faster.
    fn real(&self, span: Duration) -> Duration {
        span
    }
}

/// The system wall clock. Results are stamped with it, because the server
/// compares them with its own wall clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        Timestamp::from_unix_millis(millis)
    }
}
