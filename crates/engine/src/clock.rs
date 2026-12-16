//! Where the engine's timestamps come from.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::time::Instant;
use uptimefish_core::Timestamp;

/// The current time, for results, states, incidents and the schedule.
pub trait Clock: Send + Sync + 'static {
    fn now(&self) -> Timestamp;

    /// A latched clock discontinuity requiring the host to restart the engine.
    /// Stop initiating checks and deliveries while confirmed sends drain.
    /// The host must also request shutdown and guard its transport on resume.
    fn interrupted(&self) -> bool {
        false
    }
}

/// The system wall clock. Steps when the wall clock is adjusted, so prefer
/// [`MonotonicClock`] for the engine.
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

/// Wall-clock time read once, then advanced by the monotonic clock.
///
/// Wall-clock steps during a run move neither the schedule nor recorded
/// times. It follows Tokio's clock, so tests with paused time are
/// deterministic.
#[derive(Clone, Copy)]
pub struct MonotonicClock {
    origin: Instant,
    start: Timestamp,
}

impl MonotonicClock {
    /// Starts at the current wall-clock time.
    pub fn new() -> Self {
        Self::starting_at(SystemClock.now())
    }

    /// Starts at `start`, for tests and replays.
    pub fn starting_at(start: Timestamp) -> Self {
        Self {
            origin: Instant::now(),
            start,
        }
    }
}

impl Default for MonotonicClock {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for MonotonicClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MonotonicClock")
            .field("start", &self.start)
            .finish_non_exhaustive()
    }
}

impl Clock for MonotonicClock {
    fn now(&self) -> Timestamp {
        self.start.saturating_add(self.origin.elapsed())
    }
}

/// The instant `at` falls on, by `clock`. Times already past give now.
pub(crate) fn instant_at(clock: &dyn Clock, at: Timestamp) -> Instant {
    let wait = at.duration_since(clock.now()).unwrap_or_default();
    Instant::now() + wait
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn monotonic_clock_follows_tokio_time() {
        let clock = MonotonicClock::starting_at(Timestamp::from_unix_millis(1_000));
        assert_eq!(clock.now(), Timestamp::from_unix_millis(1_000));
        tokio::time::advance(Duration::from_secs(5)).await;
        assert_eq!(clock.now(), Timestamp::from_unix_millis(6_000));
        let at = instant_at(&clock, Timestamp::from_unix_millis(8_000));
        assert_eq!(at - Instant::now(), Duration::from_secs(2));
        let past = instant_at(&clock, Timestamp::from_unix_millis(0));
        assert_eq!(past, Instant::now());
    }

    #[test]
    fn system_clock_is_after_2020() {
        assert!(SystemClock.now() > Timestamp::from_unix_millis(1_577_836_800_000));
    }
}
