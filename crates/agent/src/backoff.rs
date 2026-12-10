//! When to call the server again after a failure.

use std::time::{Duration, SystemTime};

use crate::config::RetryPolicy;

/// Jittered exponential backoff: after the `n`th failure in a row, a delay
/// between half and all of `initial_backoff * 2^(n-1)`, capped at
/// `max_backoff`. Jitter keeps many agents that lost the server at the same
/// moment from coming back at the same moment.
#[derive(Debug, Clone)]
pub(crate) struct Backoff {
    policy: RetryPolicy,
    failures: u32,
}

impl Backoff {
    pub fn new(policy: RetryPolicy) -> Self {
        Self {
            policy,
            failures: 0,
        }
    }

    /// The delay after one more failure.
    pub fn next(&mut self) -> Duration {
        self.failures = self.failures.saturating_add(1);
        delay(&self.policy, self.failures, jitter())
    }

    /// The server asked to wait `after`. Waits that long, but never less
    /// than the backoff this failure would get anyway, nor less than
    /// `initial_backoff`, so `Retry-After: 0` or a date in the past cannot
    /// make the agent call again at once; and never more than
    /// `max_retry_after`. Counts as a failure for the backoff that follows.
    pub fn retry_after(&mut self, after: Duration) -> Duration {
        self.retry_after_with(after, jitter())
    }

    fn retry_after_with(&mut self, after: Duration, jitter: f64) -> Duration {
        self.failures = self.failures.saturating_add(1);
        let floor = delay(&self.policy, self.failures, jitter).max(self.policy.initial_backoff);
        after.max(floor).min(self.policy.max_retry_after)
    }

    /// A call succeeded.
    pub fn reset(&mut self) {
        self.failures = 0;
    }
}

/// The backoff after failure number `failures` (from 1), with `jitter` in
/// `[0, 1]` choosing between half and all of the base delay.
pub(crate) fn delay(policy: &RetryPolicy, failures: u32, jitter: f64) -> Duration {
    let doublings = failures.saturating_sub(1).min(31);
    let base = policy
        .initial_backoff
        .saturating_mul(1 << doublings)
        .min(policy.max_backoff);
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

/// A uniform random number in `[0, 1)`.
pub(crate) fn jitter() -> f64 {
    let mut bytes = [0; 8];
    // Without randomness, no jitter: the delay is still bounded.
    if getrandom::fill(&mut bytes).is_err() {
        return 0.5;
    }
    (u64::from_le_bytes(bytes) >> 11) as f64 / (1u64 << 53) as f64
}

/// A `Retry-After` value: whole seconds or an HTTP date. `None` when it is
/// neither.
pub(crate) fn parse_retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    const MAX: Duration = Duration::from_secs(86_400);
    let value = value.trim();
    let delay = if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        Duration::from_secs(value.parse().unwrap_or(MAX.as_secs()))
    } else {
        let at = httpdate::parse_http_date(value).ok()?;
        at.duration_since(now).unwrap_or_default()
    };
    Some(delay.min(MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> RetryPolicy {
        RetryPolicy {
            initial_backoff: Duration::from_secs(2),
            max_backoff: Duration::from_secs(60),
            max_retry_after: Duration::from_secs(600),
            ..RetryPolicy::default()
        }
    }

    #[test]
    fn doubles_up_to_the_cap_with_jitter_between_half_and_all() {
        let p = policy();
        let secs = |s| Duration::from_secs(s);
        assert_eq!(delay(&p, 1, 1.0), secs(2));
        assert_eq!(delay(&p, 1, 0.0), secs(1));
        assert_eq!(delay(&p, 2, 1.0), secs(4));
        assert_eq!(delay(&p, 3, 1.0), secs(8));
        assert_eq!(delay(&p, 6, 1.0), secs(60), "capped");
        assert_eq!(delay(&p, 6, 0.0), secs(30));
        assert_eq!(delay(&p, u32::MAX, 1.0), secs(60), "no overflow");
        assert_eq!(delay(&p, 2, f64::NAN), secs(2), "bad jitter is none");
        assert_eq!(delay(&p, 2, 7.0), secs(4), "jitter is clamped");
        for failures in 1..40 {
            let d = delay(&p, failures, jitter());
            assert!(d <= p.max_backoff, "{d:?}");
        }
    }

    #[test]
    fn backoff_grows_and_resets() {
        let mut backoff = Backoff::new(RetryPolicy {
            initial_backoff: Duration::from_secs(4),
            ..policy()
        });
        let first = backoff.next();
        assert!((Duration::from_secs(2)..=Duration::from_secs(4)).contains(&first));
        let second = backoff.next();
        assert!((Duration::from_secs(4)..=Duration::from_secs(8)).contains(&second));
        backoff.reset();
        assert!(backoff.next() <= Duration::from_secs(4));
    }

    /// Regression: `Retry-After: 0`, or a date already past, made the
    /// wait zero, and the agent called the server in a tight loop.
    #[test]
    fn retry_after_never_waits_less_than_the_backoff() {
        let p = policy();
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let past = parse_retry_after(&httpdate::fmt_http_date(now - Duration::from_secs(60)), now)
            .unwrap();
        for after in [Duration::ZERO, past] {
            let mut backoff = Backoff::new(p);
            for jitter in [0.0, 1.0] {
                assert!(backoff.retry_after_with(after, jitter) >= p.initial_backoff);
            }
            // The floor follows the backoff as failures repeat.
            for _ in 0..10 {
                backoff.retry_after_with(after, 0.0);
            }
            assert_eq!(
                backoff.retry_after_with(after, 1.0),
                p.max_backoff,
                "a repeated Retry-After: 0 backs off fully"
            );
        }
        let mut backoff = Backoff::new(p);
        assert_eq!(
            backoff.retry_after_with(Duration::from_secs(30), 0.5),
            Duration::from_secs(30),
            "a longer wait is honoured"
        );
        let huge = parse_retry_after("999999999999", now).unwrap();
        assert_eq!(
            backoff.retry_after_with(huge, 0.5),
            p.max_retry_after,
            "and capped"
        );
        assert!(backoff.retry_after(Duration::ZERO) >= p.initial_backoff);
    }

    #[test]
    fn jitter_is_in_range() {
        for _ in 0..1000 {
            let j = jitter();
            assert!((0.0..1.0).contains(&j));
        }
    }

    #[test]
    fn retry_after_takes_seconds_or_a_date() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        assert_eq!(parse_retry_after(" 7 ", now), Some(Duration::from_secs(7)));
        assert_eq!(
            parse_retry_after("999999999999999999999", now),
            Some(Duration::from_secs(86_400))
        );
        let later = httpdate::fmt_http_date(now + Duration::from_secs(90));
        assert_eq!(
            parse_retry_after(&later, now),
            Some(Duration::from_secs(90))
        );
        let earlier = httpdate::fmt_http_date(now - Duration::from_secs(90));
        assert_eq!(parse_retry_after(&earlier, now), Some(Duration::ZERO));
        assert_eq!(parse_retry_after("soon", now), None);
        assert_eq!(parse_retry_after("", now), None);
        assert_eq!(parse_retry_after("-5", now), None);
    }
}
