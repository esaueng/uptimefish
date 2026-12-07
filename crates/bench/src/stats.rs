//! Percentiles over recorded durations, and a timeline of a run.

use std::time::Duration;

use serde_json::{Value, json};

/// Duration samples, kept in microseconds and reported in milliseconds.
#[derive(Debug, Default)]
pub struct Samples(Vec<u64>);

impl Samples {
    pub fn push(&mut self, sample: Duration) {
        self.0
            .push(u64::try_from(sample.as_micros()).unwrap_or(u64::MAX));
    }

    /// Nearest-rank percentile, `p` in 0..=100. `None` when empty.
    fn percentile(sorted: &[u64], p: u64) -> Option<u64> {
        if sorted.is_empty() {
            return None;
        }
        let rank = (p * sorted.len() as u64).div_ceil(100).max(1);
        sorted.get(rank as usize - 1).copied()
    }

    /// p50, p95, p99 and max, in milliseconds to two decimals.
    pub fn summary(&mut self) -> Value {
        self.0.sort_unstable();
        let s = &self.0;
        let ms = |micros: Option<u64>| micros.map(|m| (m as f64 / 10.0).round() / 100.0);
        json!({
            "count": s.len(),
            "p50_ms": ms(Self::percentile(s, 50)),
            "p95_ms": ms(Self::percentile(s, 95)),
            "p99_ms": ms(Self::percentile(s, 99)),
            "max_ms": ms(s.last().copied()),
        })
    }
}

/// Checks per slice of the window, by the time each started, so a report
/// shows when failures and slow checks happened, such as only while the
/// checker's DNS cache filled at the start.
#[derive(Debug)]
pub struct Timeline {
    bucket: Duration,
    buckets: Vec<Bucket>,
}

#[derive(Debug, Default, Clone)]
struct Bucket {
    started: u64,
    failed: u64,
    /// Checks that took longer than [`Timeline::SLOW`].
    slow: u64,
    max_lag_micros: u64,
}

impl Timeline {
    /// At most this many slices, however long the window.
    const MAX_BUCKETS: u64 = 60;
    /// Shortest slice, in seconds.
    const MIN_BUCKET_S: u64 = 10;
    /// A check this slow counts as slow.
    pub const SLOW: Duration = Duration::from_secs(1);

    /// Slices of at least [`Self::MIN_BUCKET_S`] covering `window`, at most
    /// [`Self::MAX_BUCKETS`] of them.
    pub fn new(window: Duration) -> Self {
        let secs = window
            .as_secs()
            .div_ceil(Self::MAX_BUCKETS)
            .max(Self::MIN_BUCKET_S);
        let count = window.as_secs().div_ceil(secs).max(1);
        Self {
            bucket: Duration::from_secs(secs),
            buckets: vec![Bucket::default(); usize::try_from(count).unwrap_or(1)],
        }
    }

    /// Records a check that started `at` into the window. One that started
    /// after the window's end counts in the last slice.
    pub fn push(&mut self, at: Duration, lag: Duration, elapsed: Duration, failed: bool) {
        let i = usize::try_from(at.as_secs() / self.bucket.as_secs())
            .unwrap_or(usize::MAX)
            .min(self.buckets.len() - 1);
        let b = &mut self.buckets[i];
        b.started += 1;
        b.failed += u64::from(failed);
        b.slow += u64::from(elapsed > Self::SLOW);
        b.max_lag_micros = b
            .max_lag_micros
            .max(u64::try_from(lag.as_micros()).unwrap_or(u64::MAX));
    }

    pub fn summary(&self) -> Value {
        let secs = self.bucket.as_secs();
        json!({
            "bucket_s": secs,
            "buckets": self.buckets.iter().enumerate().map(|(i, b)| json!({
                "from_s": i as u64 * secs,
                "started": b.started,
                "failed": b.failed,
                "slow": b.slow,
                "max_lag_ms": (b.max_lag_micros as f64 / 10.0).round() / 100.0,
            })).collect::<Vec<_>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_slices() {
        let s = Duration::from_secs;
        // 300 s in 10 s slices.
        let mut t = Timeline::new(s(300));
        t.push(
            s(0),
            Duration::from_millis(3),
            Duration::from_millis(200),
            false,
        );
        t.push(s(9), Duration::from_millis(7), s(2), true);
        t.push(s(10), Duration::ZERO, Duration::from_millis(200), false);
        // After the end: the last slice.
        t.push(s(305), Duration::ZERO, Duration::from_millis(200), true);
        let v = t.summary();
        assert_eq!(v["bucket_s"], 10);
        let b = v["buckets"].as_array().unwrap();
        assert_eq!(b.len(), 30);
        assert_eq!(b[0]["started"], 2);
        assert_eq!(b[0]["failed"], 1);
        assert_eq!(b[0]["slow"], 1);
        assert_eq!(b[0]["max_lag_ms"], 7.0);
        assert_eq!(b[1]["from_s"], 10);
        assert_eq!(b[1]["started"], 1);
        assert_eq!(b[29]["failed"], 1);
        // A day: 60 slices of 1,440 s.
        let day = Timeline::new(s(86_400)).summary();
        assert_eq!(day["bucket_s"], 1_440);
        assert_eq!(day["buckets"].as_array().unwrap().len(), 60);
        // Shorter than a slice: one.
        assert_eq!(
            Timeline::new(s(1)).summary()["buckets"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        // 301 s: the 61st second gets a 31st slice.
        assert_eq!(
            Timeline::new(s(301)).summary()["buckets"]
                .as_array()
                .unwrap()
                .len(),
            31
        );
    }

    #[test]
    fn nearest_rank() {
        let mut s = Samples::default();
        for v in (1..=100).rev() {
            s.push(Duration::from_millis(v));
        }
        let v = s.summary();
        assert_eq!(v["p50_ms"], 50.0);
        assert_eq!(v["p95_ms"], 95.0);
        assert_eq!(v["p99_ms"], 99.0);
        assert_eq!(v["max_ms"], 100.0);
        assert_eq!(Samples::default().summary()["p50_ms"], Value::Null);
        let mut one = Samples::default();
        one.push(Duration::from_micros(1_234));
        assert_eq!(one.summary()["p99_ms"], 1.23);
    }
}
