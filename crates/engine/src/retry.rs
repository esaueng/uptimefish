//! When to retry a failed notification.

use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use uptimeworker_notify::DeliveryError;

/// Retries for retryable delivery errors: jittered exponential backoff, or
/// the destination's `Retry-After` when it sends one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Attempts in all, including the first. At least 1.
    pub max_attempts: u32,
    /// Base delay before the second attempt. Doubles for each attempt after.
    pub initial_backoff: Duration,
    /// Largest base delay.
    pub max_backoff: Duration,
    /// Longest `Retry-After` honoured. A destination asking to wait longer
    /// is given up on rather than retried early.
    pub max_retry_after: Duration,
}

impl Default for RetryPolicy {
    /// Five attempts over roughly two to four minutes.
    fn default() -> Self {
        Self {
            max_attempts: 5,
            initial_backoff: Duration::from_secs(10),
            max_backoff: Duration::from_secs(300),
            max_retry_after: Duration::from_secs(3600),
        }
    }
}

impl RetryPolicy {
    /// How long to wait after attempt number `attempt` (counting from 1)
    /// failed with `error`, or `None` to give up. `jitter` in `[0, 1]` picks
    /// the delay between half and all of the base backoff.
    pub fn delay_after(&self, attempt: u32, error: DeliveryError, jitter: f64) -> Option<Duration> {
        if attempt >= self.max_attempts || !error.is_retryable() {
            return None;
        }
        if let Some(wait) = error.retry_after() {
            return (wait <= self.max_retry_after).then_some(wait);
        }
        Some(self.backoff(attempt, jitter))
    }

    /// The jittered backoff after attempt number `attempt` failed, ignoring
    /// the attempt limit.
    pub(crate) fn backoff(&self, attempt: u32, jitter: f64) -> Duration {
        let doublings = attempt.saturating_sub(1).min(31);
        let base = self
            .initial_backoff
            .saturating_mul(1 << doublings)
            .min(self.max_backoff);
        let jitter = if jitter.is_finite() {
            jitter.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let extra = Duration::try_from_secs_f64(base.as_secs_f64() * jitter)
            .unwrap_or(base)
            .min(base);
        (base / 2).saturating_add(extra / 2)
    }
}

/// A uniform random number in `[0, 1)`, from the standard library's
/// randomly keyed hasher, which is enough to spread retries apart.
pub(crate) fn jitter() -> f64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let bits = RandomState::new().hash_one(COUNTER.fetch_add(1, Ordering::Relaxed));
    (bits >> 11) as f64 / (1u64 << 53) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    fn policy() -> RetryPolicy {
        RetryPolicy {
            max_attempts: 4,
            initial_backoff: 10 * SECOND,
            max_backoff: 25 * SECOND,
            max_retry_after: 60 * SECOND,
        }
    }

    #[test]
    fn backs_off_exponentially_with_jitter_and_a_cap() {
        let p = policy();
        let err = DeliveryError::HttpUnavailable { status: 500 };
        assert_eq!(p.delay_after(1, err, 0.0), Some(5 * SECOND));
        assert_eq!(p.delay_after(1, err, 1.0), Some(10 * SECOND));
        assert_eq!(p.delay_after(2, err, 1.0), Some(20 * SECOND));
        // Capped at 25 s.
        assert_eq!(p.delay_after(3, err, 1.0), Some(25 * SECOND));
        assert_eq!(p.delay_after(4, err, 1.0), None);
        assert_eq!(p.delay_after(2, err, f64::NAN), Some(10 * SECOND));
    }

    #[test]
    fn permanent_errors_are_not_retried() {
        let p = policy();
        assert_eq!(
            p.delay_after(1, DeliveryError::HttpRejected { status: 400 }, 0.5),
            None
        );
        assert_eq!(p.delay_after(1, DeliveryError::Tls, 0.5), None);
    }

    #[test]
    fn honours_retry_after_up_to_the_limit() {
        let p = policy();
        let limited = |secs| DeliveryError::RateLimited {
            retry_after: Some(Duration::from_secs(secs)),
        };
        assert_eq!(p.delay_after(1, limited(42), 0.0), Some(42 * SECOND));
        assert_eq!(p.delay_after(1, limited(61), 0.0), None);
        // Without a hint, the normal backoff applies.
        let no_hint = DeliveryError::RateLimited { retry_after: None };
        assert_eq!(p.delay_after(1, no_hint, 1.0), Some(10 * SECOND));
    }

    #[test]
    fn huge_attempt_numbers_saturate() {
        let p = RetryPolicy {
            max_attempts: u32::MAX,
            initial_backoff: Duration::MAX,
            max_backoff: Duration::MAX,
            max_retry_after: Duration::ZERO,
        };
        assert!(
            p.delay_after(1_000, DeliveryError::Timeout, 1.0)
                .is_some_and(|d| d > Duration::from_secs(1 << 40))
        );
    }

    #[test]
    fn jitter_is_in_range_and_varies() {
        let samples: Vec<f64> = (0..100).map(|_| jitter()).collect();
        assert!(samples.iter().all(|j| (0.0..1.0).contains(j)));
        assert!(samples.windows(2).any(|w| w[0] != w[1]));
    }
}
