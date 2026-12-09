//! `results_per_minute`: check results stored per minute, recently.

use std::collections::VecDeque;
use std::time::Duration;

use tokio::time::Instant;

/// Turns a running count of stored results into results per minute over
/// the recent past.
///
/// It keeps the count at each lease request. The rate at a request is the
/// count since the newest sample at least `window` old, or since the
/// process started while it is younger than that, divided by the minutes
/// in between. With requests every 20 s, that window is 5 to 5⅓ minutes.
/// Before the window is `min_age` long, there is no rate.
#[derive(Debug, Clone)]
pub struct ResultsRate {
    samples: VecDeque<(Instant, u64)>,
    window: Duration,
    min_age: Duration,
}

impl ResultsRate {
    /// Starts counting from `stored` results at `start`, when the process
    /// started.
    pub fn new(start: Instant, stored: u64, window: Duration, min_age: Duration) -> Self {
        Self {
            samples: VecDeque::from([(start, stored)]),
            window,
            min_age,
        }
    }

    /// Records `stored` results at `now` and returns the rate per minute,
    /// or `None` while the window is shorter than `min_age`.
    pub fn sample(&mut self, now: Instant, stored: u64) -> Option<f64> {
        // Keep the newest sample that is at least a window old, and
        // everything after it.
        while self
            .samples
            .get(1)
            .is_some_and(|&(at, _)| now.saturating_duration_since(at) >= self.window)
        {
            self.samples.pop_front();
        }
        let &(since, base) = self.samples.front()?;
        self.samples.push_back((now, stored));
        let elapsed = now.saturating_duration_since(since);
        if elapsed < self.min_age || elapsed.is_zero() {
            return None;
        }
        let results = stored.saturating_sub(base) as f64;
        Some(results * 60.0 / elapsed.as_secs_f64())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: Duration = Duration::from_secs(1);
    const WINDOW: Duration = Duration::from_secs(300);
    const MIN_AGE: Duration = Duration::from_secs(60);

    #[test]
    fn nothing_in_the_first_minute() {
        let start = Instant::now();
        let mut rate = ResultsRate::new(start, 0, WINDOW, MIN_AGE);
        assert_eq!(rate.sample(start, 0), None);
        assert_eq!(rate.sample(start + 20 * SEC, 40), None);
        assert_eq!(rate.sample(start + 59 * SEC, 118), None);
        // At a minute, the whole minute counts.
        assert_eq!(rate.sample(start + 60 * SEC, 120), Some(120.0));
    }

    #[test]
    fn a_young_process_divides_by_its_age() {
        let start = Instant::now();
        let mut rate = ResultsRate::new(start, 0, WINDOW, MIN_AGE);
        for k in 1..=6 {
            rate.sample(start + k * 20 * SEC, k as u64 * 20);
        }
        // 2 minutes, 120 results.
        assert_eq!(rate.sample(start + 120 * SEC, 120), Some(60.0));
        // 4 minutes, 120 more results.
        assert_eq!(rate.sample(start + 240 * SEC, 240), Some(60.0));
    }

    #[test]
    fn an_older_process_uses_the_last_five_minutes() {
        let start = Instant::now();
        let mut rate = ResultsRate::new(start, 0, WINDOW, MIN_AGE);
        let mut stored = 0;
        let mut at = start;
        // 10 minutes at 30 a minute, sampled every 20 s.
        for _ in 0..30 {
            at += 20 * SEC;
            stored += 10;
            rate.sample(at, stored);
        }
        // Then the database fails: nothing is stored for 2 minutes. The
        // window is the 5 minutes since the sample 5 minutes back.
        for _ in 0..6 {
            at += 20 * SEC;
            rate.sample(at, stored);
        }
        let now = at + 20 * SEC;
        let got = rate.sample(now, stored).unwrap();
        // From 7:20 to 12:20, results were stored only until 10:00: 80 of
        // them, 16 a minute.
        assert!((got - 16.0).abs() < 1e-9, "{got}");
        // Only samples within the window, and the one before it, are kept.
        assert!(rate.samples.len() <= 17, "{}", rate.samples.len());
    }

    #[test]
    fn a_long_gap_still_gives_a_rate() {
        let start = Instant::now();
        let mut rate = ResultsRate::new(start, 0, WINDOW, MIN_AGE);
        rate.sample(start + 60 * SEC, 60);
        // Requests stalled for 10 minutes: the rate covers the whole gap
        // rather than nothing.
        let got = rate.sample(start + 660 * SEC, 660).unwrap();
        assert!((got - 60.0).abs() < 1e-9, "{got}");
    }
}
