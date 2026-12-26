//! In-memory rate limits for logins, heartbeat pings, status-page
//! subscriptions, push agents and checks on request.
//!
//! Each limiter is a set of token buckets keyed by IP address, email, token
//! hash or id. A bucket holds up to `capacity` tokens and refills at
//! `capacity` per `period`; each counted request takes one. The limits live
//! in one process, which suits the single self-hosted binary; a hosted
//! platform with several API processes also limits at its proxy.
//!
//! Memory is bounded: a limiter keeps at most `max_keys` buckets. When it is
//! full, buckets that have refilled completely are dropped first, since they
//! are the same as no bucket, and then the fullest ones. So someone who
//! floods a limiter with new keys evicts their own buckets before the
//! nearly empty bucket of an account under attack.

use std::collections::HashMap;
use std::hash::Hash;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::Duration;

use uptimefish_core::Timestamp;

/// Login attempts per client IP address.
pub(crate) const LOGIN_PER_IP: (u32, Duration) = (20, Duration::from_secs(15 * 60));
/// Failed logins per account (email address).
pub(crate) const LOGIN_FAILURES_PER_ACCOUNT: (u32, Duration) = (5, Duration::from_secs(15 * 60));
/// Heartbeat pings per client IP address.
pub(crate) const PINGS_PER_IP: (u32, Duration) = (120, Duration::from_secs(60));
/// Heartbeat pings per ping token.
pub(crate) const PINGS_PER_TOKEN: (u32, Duration) = (10, Duration::from_secs(60));
/// Status-page subscription requests per client IP address.
pub(crate) const SUBSCRIBE_PER_IP: (u32, Duration) = (10, Duration::from_secs(3600));
/// Status-page subscription requests per page, from everyone.
pub(crate) const SUBSCRIBE_PER_PAGE: (u32, Duration) = (100, Duration::from_secs(3600));
/// Calls to the agent endpoints per client IP address, authenticated or
/// not.
pub(crate) const AGENT_CALLS_PER_IP: (u32, Duration) = (600, Duration::from_secs(60));
/// Calls to the agent endpoints per agent. An agent fetching its
/// configuration and sending results every few seconds stays far below it.
pub(crate) const AGENT_CALLS_PER_AGENT: (u32, Duration) = (120, Duration::from_secs(60));
/// Results an agent's batches may hand the engine, per agent, before
/// scaling. Each costs a database write, so the call limit alone, with up
/// to [`MAX_BATCH_RESULTS`](uptimefish_core::agent::MAX_BATCH_RESULTS) in
/// each call, would let one agent token keep the database busy. The
/// allowance grows with the agent's own monitors: see
/// [`agent_results_scale`].
pub(crate) const AGENT_RESULTS_PER_AGENT: (u32, Duration) = (1_000, Duration::from_secs(60));
/// How many times its monitors' own rate an agent may send, so one coming
/// back after an outage catches up on its backlog three times as fast as
/// new results arrive.
pub(crate) const AGENT_CATCH_UP: f64 = 4.0;

/// Checks a person may ask for per monitor, from everyone: three at once,
/// then one every 10 s, twice as often as the shortest interval checks it.
pub(crate) const CHECKS_PER_MONITOR: (u32, Duration) = (3, Duration::from_secs(30));

/// How far to scale [`AGENT_RESULTS_PER_AGENT`] for an agent whose active
/// monitors produce `per_minute` results a minute: to [`AGENT_CATCH_UP`]
/// times that, and never below the base.
pub(crate) fn agent_results_scale(per_minute: f64) -> f64 {
    let base =
        f64::from(AGENT_RESULTS_PER_AGENT.0) * 60.0 / AGENT_RESULTS_PER_AGENT.1.as_secs_f64();
    (AGENT_CATCH_UP * per_minute / base).max(1.0)
}

/// Most buckets one limiter keeps.
pub(crate) const MAX_KEYS: usize = 10_000;

/// The API's limiters.
#[derive(Debug)]
pub(crate) struct Limiters {
    pub login_ip: RateLimiter<IpAddr>,
    pub login_account: RateLimiter<String>,
    pub ping_ip: RateLimiter<IpAddr>,
    pub ping_token: RateLimiter<[u8; 32]>,
    pub subscribe_ip: RateLimiter<IpAddr>,
    pub subscribe_page: RateLimiter<u64>,
    pub agent_ip: RateLimiter<IpAddr>,
    /// Keyed by the agent's location id.
    pub agent: RateLimiter<u64>,
    /// Results, not calls, keyed by the agent's location id.
    pub agent_results: RateLimiter<u64>,
    /// Keyed by the monitor's id.
    pub check_now: RateLimiter<u64>,
}

impl Default for Limiters {
    fn default() -> Self {
        Self {
            login_ip: RateLimiter::new(LOGIN_PER_IP, MAX_KEYS),
            login_account: RateLimiter::new(LOGIN_FAILURES_PER_ACCOUNT, MAX_KEYS),
            ping_ip: RateLimiter::new(PINGS_PER_IP, MAX_KEYS),
            ping_token: RateLimiter::new(PINGS_PER_TOKEN, MAX_KEYS),
            subscribe_ip: RateLimiter::new(SUBSCRIBE_PER_IP, MAX_KEYS),
            subscribe_page: RateLimiter::new(SUBSCRIBE_PER_PAGE, MAX_KEYS),
            agent_ip: RateLimiter::new(AGENT_CALLS_PER_IP, MAX_KEYS),
            agent: RateLimiter::new(AGENT_CALLS_PER_AGENT, MAX_KEYS),
            agent_results: RateLimiter::new(AGENT_RESULTS_PER_AGENT, MAX_KEYS),
            check_now: RateLimiter::new(CHECKS_PER_MONITOR, MAX_KEYS),
        }
    }
}

/// Token buckets by key.
#[derive(Debug)]
pub(crate) struct RateLimiter<K> {
    capacity: f64,
    /// Milliseconds to refill one token.
    refill_ms: f64,
    max_keys: usize,
    buckets: Mutex<HashMap<K, Bucket>>,
}

#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: f64,
    updated: i64,
    /// The scale of the bucket's last take: its capacity and refill rate
    /// are the limiter's times this.
    scale: f64,
}

impl<K: Hash + Eq + Clone> RateLimiter<K> {
    pub(crate) fn new((capacity, period): (u32, Duration), max_keys: usize) -> Self {
        let capacity = f64::from(capacity.max(1));
        Self {
            capacity,
            refill_ms: period.as_millis() as f64 / capacity,
            max_keys: max_keys.max(1),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// Takes a token for `key`, or returns how long until one is available.
    pub(crate) fn take(&self, key: &K, now: Timestamp) -> Result<(), Duration> {
        self.take_n(key, 1, now)
    }

    /// Takes `n` tokens for `key` at once, or none and returns how long
    /// until `n` are available. `n` is capped at the capacity, so a request
    /// for more is not refused for good.
    pub(crate) fn take_n(&self, key: &K, n: u32, now: Timestamp) -> Result<(), Duration> {
        self.take_n_scaled(key, n, 1.0, now)
    }

    /// [`take_n`](Self::take_n) with the capacity and refill rate both
    /// multiplied by `scale` (at least 1), for a key whose allowance
    /// depends on more than the limiter knows. The bucket keeps the scale,
    /// so eviction judges it by its own capacity.
    pub(crate) fn take_n_scaled(
        &self,
        key: &K,
        n: u32,
        scale: f64,
        now: Timestamp,
    ) -> Result<(), Duration> {
        let scale = if scale.is_finite() {
            scale.max(1.0)
        } else {
            1.0
        };
        let capacity = self.capacity * scale;
        let refill_ms = self.refill_ms / scale;
        let n = f64::from(n).min(capacity);
        let now = now.as_unix_millis();
        let mut buckets = self.lock();
        if !buckets.contains_key(key) && buckets.len() >= self.max_keys {
            self.evict(&mut buckets, now);
        }
        let bucket = buckets.entry(key.clone()).or_insert(Bucket {
            tokens: capacity,
            updated: now,
            scale,
        });
        let elapsed = now.saturating_sub(bucket.updated).max(0) as f64;
        bucket.tokens = (bucket.tokens + elapsed / refill_ms).min(capacity);
        bucket.updated = bucket.updated.max(now);
        bucket.scale = scale;
        if bucket.tokens >= n {
            bucket.tokens -= n;
            Ok(())
        } else {
            let wait = ((n - bucket.tokens) * refill_ms).ceil();
            Err(Duration::from_millis(wait as u64))
        }
    }

    /// Gives back one token taken for `key`, without touching tokens other
    /// requests have taken meanwhile.
    pub(crate) fn refund(&self, key: &K) {
        if let Some(bucket) = self.lock().get_mut(key) {
            bucket.tokens = (bucket.tokens + 1.0).min(self.capacity * bucket.scale);
        }
    }

    /// How full `bucket` is at `now`, from 0 to 1 of its own capacity.
    fn fullness(&self, bucket: Bucket, now: i64) -> f64 {
        let capacity = self.capacity * bucket.scale;
        let elapsed = now.saturating_sub(bucket.updated).max(0) as f64;
        let tokens = (bucket.tokens + elapsed * bucket.scale / self.refill_ms).min(capacity);
        tokens / capacity
    }

    /// Frees room for one more key.
    fn evict(&self, buckets: &mut HashMap<K, Bucket>, now: i64) {
        buckets.retain(|_, bucket| self.fullness(*bucket, now) < 1.0);
        while buckets.len() >= self.max_keys {
            let fullest = buckets
                .iter()
                .max_by(|a, b| {
                    self.fullness(*a.1, now)
                        .total_cmp(&self.fullness(*b.1, now))
                })
                .map(|(key, _)| key.clone());
            match fullest {
                Some(key) => buckets.remove(&key),
                None => break,
            };
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<K, Bucket>> {
        // A panic while holding the lock leaves the map consistent.
        self.buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(ms: i64) -> Timestamp {
        Timestamp::from_unix_millis(ms)
    }

    #[test]
    fn allows_capacity_then_refills() {
        let limiter = RateLimiter::new((3, Duration::from_secs(3)), 10);
        for _ in 0..3 {
            assert_eq!(limiter.take(&"a", ts(0)), Ok(()));
        }
        assert_eq!(limiter.take(&"a", ts(0)), Err(Duration::from_millis(1_000)));
        assert_eq!(limiter.take(&"b", ts(0)), Ok(()), "keys are independent");
        assert_eq!(limiter.take(&"a", ts(1_000)), Ok(()));
        assert!(limiter.take(&"a", ts(1_000)).is_err());
    }

    #[test]
    fn takes_several_at_once_or_none() {
        let limiter = RateLimiter::new((10, Duration::from_secs(10)), 10);
        assert_eq!(limiter.take_n(&"a", 6, ts(0)), Ok(()));
        // Four left: six more are refused whole, and the four stay.
        assert_eq!(
            limiter.take_n(&"a", 6, ts(0)),
            Err(Duration::from_millis(2_000))
        );
        assert_eq!(limiter.take_n(&"a", 4, ts(0)), Ok(()));
        assert!(limiter.take(&"a", ts(0)).is_err());
        // More than the capacity waits for a full bucket, not forever.
        assert_eq!(
            limiter.take_n(&"a", 50, ts(0)),
            Err(Duration::from_millis(10_000))
        );
        assert_eq!(limiter.take_n(&"a", 50, ts(10_000)), Ok(()));
    }

    #[test]
    fn scaled_takes_grow_capacity_and_refill() {
        let limiter = RateLimiter::new((10, Duration::from_secs(10)), 10);
        // Three times the capacity, refilled three times as fast.
        assert_eq!(limiter.take_n_scaled(&"a", 30, 3.0, ts(0)), Ok(()));
        assert_eq!(
            limiter.take_n_scaled(&"a", 3, 3.0, ts(0)),
            Err(Duration::from_millis(1_000))
        );
        assert_eq!(limiter.take_n_scaled(&"a", 3, 3.0, ts(1_000)), Ok(()));
        // Never below the base, whatever the scale.
        for (key, scale) in [
            ("b", 0.0),
            ("c", -1.0),
            ("d", f64::NAN),
            ("e", f64::INFINITY),
        ] {
            assert_eq!(limiter.take_n_scaled(&key, 10, scale, ts(0)), Ok(()));
            assert!(limiter.take_n_scaled(&key, 1, scale, ts(0)).is_err());
        }
    }

    #[test]
    fn eviction_judges_a_scaled_bucket_by_its_own_capacity() {
        let limiter = RateLimiter::new((1_000, Duration::from_secs(60)), 2);
        // A scaled bucket nearly spent, though more than the base remains...
        limiter.take_n_scaled(&"big", 23_000, 24.0, ts(0)).unwrap();
        // ...and a plain one barely used.
        limiter.take(&"small", ts(0)).unwrap();
        // A new key evicts the fuller one, not the nearly spent one.
        limiter.take(&"new", ts(0)).unwrap();
        assert_eq!(
            limiter.take_n_scaled(&"big", 1_001, 24.0, ts(0)),
            Err(Duration::from_millis(3)),
            "still nearly spent"
        );
    }

    #[test]
    fn agents_may_send_four_times_their_own_rate() {
        assert_eq!(agent_results_scale(0.0), 1.0);
        assert_eq!(agent_results_scale(250.0), 1.0);
        // 2,000 monitors every 20 s: 6,000 a minute, allowed 24,000.
        assert_eq!(agent_results_scale(6_000.0), 24.0);
    }

    #[test]
    fn refunds_return_one_token() {
        let limiter = RateLimiter::new((3, Duration::from_secs(3_000)), 10);
        for _ in 0..3 {
            limiter.take(&"a", ts(0)).unwrap();
        }
        limiter.refund(&"a");
        assert_eq!(limiter.take(&"a", ts(0)), Ok(()));
        assert!(limiter.take(&"a", ts(0)).is_err(), "only one was refunded");
        // Never above capacity.
        let fresh = RateLimiter::new((2, Duration::from_secs(60)), 10);
        fresh.take(&"b", ts(0)).unwrap();
        for _ in 0..5 {
            fresh.refund(&"b");
        }
        fresh.take(&"b", ts(0)).unwrap();
        fresh.take(&"b", ts(0)).unwrap();
        assert!(fresh.take(&"b", ts(0)).is_err());
        // Unknown keys are left alone.
        fresh.refund(&"c");
        assert_eq!(fresh.len(), 1);
    }

    #[test]
    fn bounded_and_keeps_limited_keys() {
        let limiter = RateLimiter::new((2, Duration::from_secs(60)), 4);
        limiter.take(&0, ts(0)).unwrap();
        limiter.take(&0, ts(0)).unwrap();
        assert!(limiter.take(&0, ts(0)).is_err());
        // Flood with fresh keys: the exhausted bucket survives.
        for key in 1..100 {
            limiter.take(&key, ts(0)).unwrap();
            assert!(limiter.len() <= 4);
        }
        assert!(limiter.take(&0, ts(0)).is_err());
    }

    #[test]
    fn clock_going_backwards_does_not_refill() {
        let limiter = RateLimiter::new((1, Duration::from_secs(60)), 4);
        limiter.take(&0, ts(10_000)).unwrap();
        assert!(limiter.take(&0, ts(0)).is_err());
    }
}
