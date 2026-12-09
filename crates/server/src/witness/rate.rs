//! The figures: check results stored and expected per minute, over the
//! same recent window.

use std::collections::VecDeque;
use std::time::Duration;

use tokio::time::Instant;
use uptimefish_engine::Throughput;

/// Both figures, per minute, over one window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowStats {
    pub results_per_minute: f64,
    pub expected_per_minute: f64,
}

/// Turns the engine's running totals into rates over the recent past.
///
/// It keeps the totals at each lease request, from the first one at which
/// the engine had started. The rates at a request are the growth of both
/// totals since the newest sample at least `window` old, or since the first
/// sample while there is none that old, divided by the minutes in between.
/// With requests every 20 s, that window is 5 to 5⅓ minutes. Because both
/// figures come from the same two samples, they always cover the same
/// stretch of time. Before the window is `min_span` long, or while the
/// engine has not started, there are no figures.
#[derive(Debug, Clone)]
pub struct FiguresWindow {
    samples: VecDeque<Sample>,
    window: Duration,
    min_span: Duration,
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    at: Instant,
    stored: u64,
    expected: f64,
}

impl FiguresWindow {
    pub fn new(window: Duration, min_span: Duration) -> Self {
        Self {
            samples: VecDeque::new(),
            window,
            min_span,
        }
    }

    /// Records the totals at `now` and returns the figures, if there are
    /// any yet.
    pub fn sample(&mut self, now: Instant, totals: Throughput) -> Option<WindowStats> {
        if !totals.started {
            return None;
        }
        // Keep the newest sample that is at least a window old, and
        // everything after it.
        while self
            .samples
            .get(1)
            .is_some_and(|s| now.saturating_duration_since(s.at) >= self.window)
        {
            self.samples.pop_front();
        }
        let base = self.samples.front().copied();
        self.samples.push_back(Sample {
            at: now,
            stored: totals.stored,
            expected: totals.expected,
        });
        let base = base?;
        let elapsed = now.saturating_duration_since(base.at);
        if elapsed < self.min_span || elapsed.is_zero() {
            return None;
        }
        let minutes = elapsed.as_secs_f64() / 60.0;
        Some(WindowStats {
            results_per_minute: totals.stored.saturating_sub(base.stored) as f64 / minutes,
            expected_per_minute: (totals.expected - base.expected).max(0.0) / minutes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: Duration = Duration::from_secs(1);
    const WINDOW: Duration = Duration::from_secs(300);
    const MIN_SPAN: Duration = Duration::from_secs(60);

    fn totals(stored: u64, expected: f64) -> Throughput {
        Throughput {
            started: true,
            stored,
            expected,
            expected_per_minute: 0.0,
        }
    }

    fn near(stats: WindowStats, results: f64, expected: f64) {
        assert!(
            (stats.results_per_minute - results).abs() < 1e-9
                && (stats.expected_per_minute - expected).abs() < 1e-9,
            "{stats:?}, wanted {results} and {expected}"
        );
    }

    #[test]
    fn nothing_until_the_engine_has_started_and_a_minute_passed() {
        let start = Instant::now();
        let mut window = FiguresWindow::new(WINDOW, MIN_SPAN);
        // An engine stuck loading its monitors reports no figures at all,
        // however long it takes, rather than a healthy-looking 0 / 0.
        let stuck = Throughput {
            started: false,
            ..totals(0, 0.0)
        };
        for k in 0..30 {
            assert_eq!(window.sample(start + k * 20 * SEC, stuck), None);
        }
        // The window starts once the engine has.
        let begun = start + 600 * SEC;
        assert_eq!(window.sample(begun, totals(0, 0.0)), None);
        assert_eq!(window.sample(begun + 40 * SEC, totals(80, 80.0)), None);
        near(
            window.sample(begun + 60 * SEC, totals(120, 120.0)).unwrap(),
            120.0,
            120.0,
        );
    }

    #[test]
    fn a_young_window_divides_by_its_length() {
        let start = Instant::now();
        let mut window = FiguresWindow::new(WINDOW, MIN_SPAN);
        window.sample(start, totals(0, 0.0));
        for k in 1..=6 {
            window.sample(start + k * 20 * SEC, totals(k as u64 * 20, k as f64 * 20.0));
        }
        near(
            window
                .sample(start + 240 * SEC, totals(240, 240.0))
                .unwrap(),
            60.0,
            60.0,
        );
    }

    /// Regression: expected used to be the rate at the moment of the
    /// request while results were a 5-minute average, so resuming many
    /// monitors after an idle spell paged although every check succeeded.
    #[test]
    fn a_batch_resume_moves_both_figures_together() {
        let start = Instant::now();
        let mut window = FiguresWindow::new(WINDOW, MIN_SPAN);
        let mut at = start;
        // Idle for 10 minutes: nothing scheduled.
        for _ in 0..=30 {
            window.sample(at, totals(0, 0.0));
            at += 20 * SEC;
        }
        // Then 30 monitors every 20 s: 90 a minute, stored as called for.
        let mut stored = 0;
        let mut expected = 0.0;
        for _ in 0..3 {
            stored += 30;
            expected += 30.0;
            let now = Throughput {
                expected_per_minute: 90.0,
                ..totals(stored, expected)
            };
            let stats = window.sample(at, now).unwrap();
            assert!(
                stats.results_per_minute >= 0.5 * stats.expected_per_minute,
                "{stats:?}"
            );
            near(stats, stats.expected_per_minute, stats.expected_per_minute);
            at += 20 * SEC;
        }
    }

    #[test]
    fn an_older_window_covers_the_last_five_minutes() {
        let start = Instant::now();
        let mut window = FiguresWindow::new(WINDOW, MIN_SPAN);
        window.sample(start, totals(0, 0.0));
        let mut stored = 0;
        let mut expected = 0.0;
        let mut at = start;
        // 10 minutes at 30 a minute, sampled every 20 s.
        for _ in 0..30 {
            at += 20 * SEC;
            stored += 10;
            expected += 10.0;
            window.sample(at, totals(stored, expected));
        }
        // Then the database fails: nothing is stored for 2 minutes, while
        // the schedule still calls for 30 a minute.
        for _ in 0..6 {
            at += 20 * SEC;
            expected += 10.0;
            window.sample(at, totals(stored, expected));
        }
        at += 20 * SEC;
        expected += 10.0;
        // From 7:20 to 12:20, results were stored only until 10:00: 80 of
        // them, 16 a minute, against 30 a minute expected.
        near(
            window.sample(at, totals(stored, expected)).unwrap(),
            16.0,
            30.0,
        );
        // Only samples within the window, and the one before it, are kept.
        assert!(window.samples.len() <= 17, "{}", window.samples.len());
    }

    #[test]
    fn a_long_gap_still_gives_figures() {
        let start = Instant::now();
        let mut window = FiguresWindow::new(WINDOW, MIN_SPAN);
        window.sample(start, totals(0, 0.0));
        window.sample(start + 60 * SEC, totals(60, 60.0));
        // Requests stalled for 10 minutes: the figures cover the whole gap
        // rather than nothing.
        near(
            window
                .sample(start + 660 * SEC, totals(660, 660.0))
                .unwrap(),
            60.0,
            60.0,
        );
    }
}
