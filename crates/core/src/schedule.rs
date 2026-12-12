//! Check intervals and jittered scheduling.
//!
//! Each monitor runs on a fixed grid of slots, `phase + k * interval`, counted
//! from the Unix epoch. The phase is derived from the monitor id, so monitors
//! sharing an interval spread evenly across it instead of all firing on the
//! minute. Because the grid is fixed, a monitor keeps the same slots across
//! restarts and on every node, and the next run never drifts. A checker that
//! falls behind skips to the next slot rather than bursting to catch up.

use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::id::MonitorId;
use crate::time::Timestamp;

/// How often a monitor is checked, in whole seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct Interval(u32);

/// An interval outside the allowed range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("the interval must be between {min} and {max} seconds", min = Interval::MIN.0, max = Interval::MAX.0)]
pub struct IntervalError;

impl Interval {
    /// The shortest interval any deployment allows. Plans may set a longer floor.
    pub const MIN: Self = Self(20);
    /// One day.
    pub const MAX: Self = Self(86_400);

    pub const fn from_secs(secs: u32) -> Result<Self, IntervalError> {
        if secs < Self::MIN.0 || secs > Self::MAX.0 {
            return Err(IntervalError);
        }
        Ok(Self(secs))
    }

    pub const fn as_secs(self) -> u32 {
        self.0
    }

    pub const fn duration(self) -> Duration {
        Duration::from_secs(self.0 as u64)
    }

    const fn millis(self) -> i64 {
        self.0 as i64 * 1000
    }
}

impl TryFrom<u32> for Interval {
    type Error = IntervalError;

    fn try_from(secs: u32) -> Result<Self, Self::Error> {
        Self::from_secs(secs)
    }
}

impl From<Interval> for u32 {
    fn from(interval: Interval) -> Self {
        interval.0
    }
}

impl fmt::Display for Interval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}s", self.0)
    }
}

/// The monitor's offset within each interval, in `[0, interval)`.
///
/// Stable across versions, platforms and processes: it uses SplitMix64, not
/// the standard library's randomly seeded hasher.
pub fn phase(monitor: MonitorId, interval: Interval) -> Duration {
    let offset = splitmix64(monitor.get()) % interval.millis() as u64;
    Duration::from_millis(offset)
}

/// The first slot at or after `now`.
pub fn first_due(monitor: MonitorId, interval: Interval, now: Timestamp) -> Timestamp {
    let step = interval.millis();
    let phase = phase(monitor, interval).as_millis() as i64;
    let now = now.as_unix_millis();
    // Slots are phase + k * step. Find the smallest one >= now.
    let since_phase = now.saturating_sub(phase);
    let k = since_phase.div_euclid(step) + i64::from(since_phase.rem_euclid(step) != 0);
    Timestamp::from_unix_millis(phase.saturating_add(k.saturating_mul(step)))
}

/// The start of the slot `at` falls in: the last slot at or before `at`. A
/// check that waited for a permit starts a little after its slot, so this
/// is how a result is matched to the slot it ran for.
pub fn slot_start(monitor: MonitorId, interval: Interval, at: Timestamp) -> Timestamp {
    let step = interval.millis();
    let phase = phase(monitor, interval).as_millis() as i64;
    let since_phase = at.as_unix_millis().saturating_sub(phase);
    let k = since_phase.div_euclid(step);
    Timestamp::from_unix_millis(phase.saturating_add(k.saturating_mul(step)))
}

/// The slot to run after the one at `previous`:the first slot strictly after
/// `previous` and not before `now`. When the checker is on time this is
/// `previous + interval`. When it has fallen behind, the missed slots are skipped.
pub fn next_due(
    monitor: MonitorId,
    interval: Interval,
    previous: Timestamp,
    now: Timestamp,
) -> Timestamp {
    let after_previous = Timestamp::from_unix_millis(previous.as_unix_millis().saturating_add(1));
    first_due(monitor, interval, after_previous.max(now))
}

/// SplitMix64 finalizer: a fast, well-mixed, fixed 64-bit hash.
fn splitmix64(x: u64) -> u64 {
    let mut z = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Interval = match Interval::from_secs(60) {
        Ok(i) => i,
        Err(_) => panic!(),
    };

    fn ts(ms: i64) -> Timestamp {
        Timestamp::from_unix_millis(ms)
    }

    #[test]
    fn interval_bounds() {
        assert_eq!(Interval::from_secs(19), Err(IntervalError));
        assert!(Interval::from_secs(20).is_ok());
        assert!(Interval::from_secs(86_400).is_ok());
        assert_eq!(Interval::from_secs(86_401), Err(IntervalError));
        assert_eq!(
            serde_json::from_str::<Interval>("180").unwrap().as_secs(),
            180
        );
        assert!(serde_json::from_str::<Interval>("5").is_err());
    }

    #[test]
    fn phase_is_stable_and_in_range() {
        // Fixed values guard against an accidental change of hash, which would
        // move every monitor's slots on upgrade.
        assert_eq!(
            phase(MonitorId(1), MINUTE),
            Duration::from_millis(splitmix64(1) % 60_000)
        );
        assert_eq!(splitmix64(0), 0xe220_a839_7b1d_cdaf);
        assert_eq!(splitmix64(1), 0x910a_2dec_8902_5cc1);
        for id in 0..10_000 {
            assert!(phase(MonitorId(id), MINUTE) < MINUTE.duration());
        }
    }

    #[test]
    fn phases_spread_across_the_interval() {
        // 6,000 monitors on a 60 s interval: each 1-second bucket should hold
        // about 100. Allow a wide margin; a bad hash would cluster badly.
        let mut buckets = [0u32; 60];
        for id in 0..6_000 {
            buckets[(phase(MonitorId(id), MINUTE).as_secs()) as usize] += 1;
        }
        assert!(
            buckets.iter().all(|&n| (60..=140).contains(&n)),
            "{buckets:?}"
        );
    }

    #[test]
    fn first_due_lands_on_the_grid() {
        let id = MonitorId(7);
        let p = phase(id, MINUTE).as_millis() as i64;
        for now in [0, 1, p - 1, p, p + 1, 59_999, 60_000 + p, 1_700_000_000_123] {
            let due = first_due(id, MINUTE, ts(now)).as_unix_millis();
            assert!(due >= now, "due {due} before now {now}");
            assert!(due - now < 60_000, "due {due} too far after {now}");
            assert_eq!((due - p).rem_euclid(60_000), 0, "due {due} off the grid");
        }
        assert_eq!(first_due(id, MINUTE, ts(p)).as_unix_millis(), p);
    }

    #[test]
    fn next_due_keeps_cadence_and_skips_missed_slots() {
        let id = MonitorId(99);
        let start = first_due(id, MINUTE, ts(1_700_000_000_000));
        let on_time = next_due(
            id,
            MINUTE,
            start,
            start.saturating_add(Duration::from_secs(1)),
        );
        assert_eq!(on_time.duration_since(start), Some(MINUTE.duration()));

        // Five minutes late: run at the next slot after now, not five times.
        let late_now = start.saturating_add(Duration::from_secs(300) + Duration::from_millis(10));
        let late = next_due(id, MINUTE, start, late_now);
        assert!(late >= late_now);
        assert!(late.duration_since(late_now).unwrap() < MINUTE.duration());
        assert_eq!(late.duration_since(start).unwrap().as_millis() % 60_000, 0);

        // Strictly after the previous slot even when called at that instant.
        assert!(next_due(id, MINUTE, start, start) > start);
    }

    #[test]
    fn slot_start_is_the_last_slot_at_or_before() {
        let id = MonitorId(7);
        let p = phase(id, MINUTE).as_millis() as i64;
        for now in [0, 1, p - 1, p, p + 1, 59_999, 60_000 + p, 1_700_000_000_123] {
            let start = slot_start(id, MINUTE, ts(now)).as_unix_millis();
            assert!(start <= now, "slot {start} after {now}");
            assert!(now - start < 60_000, "slot {start} too far before {now}");
            assert_eq!(
                (start - p).rem_euclid(60_000),
                0,
                "slot {start} off the grid"
            );
        }
        // A slot's own time and anything up to the next slot share it.
        let slot = first_due(id, MINUTE, ts(1_700_000_000_000));
        assert_eq!(slot_start(id, MINUTE, slot), slot);
        assert_eq!(
            slot_start(
                id,
                MINUTE,
                slot.saturating_add(Duration::from_millis(59_999))
            ),
            slot
        );
        assert_eq!(
            slot_start(id, MINUTE, slot.saturating_add(MINUTE.duration())),
            slot.saturating_add(MINUTE.duration())
        );
        assert!(slot_start(id, MINUTE, ts(-1)) <= ts(-1));
    }

    #[test]
    fn handles_times_before_the_epoch() {
        let due = first_due(MonitorId(3), MINUTE, ts(-1));
        assert!(due >= ts(-1));
    }
}
