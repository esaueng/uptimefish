//! Percentiles over recorded durations.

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

#[cfg(test)]
mod tests {
    use super::*;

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
