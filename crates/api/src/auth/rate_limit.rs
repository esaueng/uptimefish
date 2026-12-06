//! In-memory rate limits for logins and heartbeat pings.
//!
//! Each limiter is a set of token buckets keyed by IP address, email or
//! token hash. A bucket holds up to `capacity` tokens and refills at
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

use uptimeworker_core::Timestamp;

/// Login attempts per client IP address.
pub(crate) const LOGIN_PER_IP: (u32, Duration) = (20, Duration::from_secs(15 * 60));
/// Failed logins per account (email address).
pub(crate) const LOGIN_FAILURES_PER_ACCOUNT: (u32, Duration) = (5, Duration::from_secs(15 * 60));
/// Heartbeat pings per client IP address.
pub(crate) const PINGS_PER_IP: (u32, Duration) = (120, Duration::from_secs(60));
/// Heartbeat pings per ping token.
pub(crate) const PINGS_PER_TOKEN: (u32, Duration) = (10, Duration::from_secs(60));
/// Most buckets one limiter keeps.
pub(crate) const MAX_KEYS: usize = 10_000;

/// The API's limiters.
#[derive(Debug)]
pub(crate) struct Limiters {
    pub login_ip: RateLimiter<IpAddr>,
    pub login_account: RateLimiter<String>,
    pub ping_ip: RateLimiter<IpAddr>,
    pub ping_token: RateLimiter<[u8; 32]>,
}

impl Default for Limiters {
    fn default() -> Self {
        Self {
            login_ip: RateLimiter::new(LOGIN_PER_IP, MAX_KEYS),
            login_account: RateLimiter::new(LOGIN_FAILURES_PER_ACCOUNT, MAX_KEYS),
            ping_ip: RateLimiter::new(PINGS_PER_IP, MAX_KEYS),
            ping_token: RateLimiter::new(PINGS_PER_TOKEN, MAX_KEYS),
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
        self.update(key, now, true)
    }

    /// Whether `key` has a token, without taking it.
    pub(crate) fn check(&self, key: &K, now: Timestamp) -> Result<(), Duration> {
        self.update(key, now, false)
    }

    /// Forgets `key`, refilling its bucket.
    pub(crate) fn reset(&self, key: &K) {
        self.lock().remove(key);
    }

    fn update(&self, key: &K, now: Timestamp, take: bool) -> Result<(), Duration> {
        let now = now.as_unix_millis();
        let mut buckets = self.lock();
        if !buckets.contains_key(key) {
            if !take {
                return Ok(());
            }
            if buckets.len() >= self.max_keys {
                self.evict(&mut buckets, now);
            }
        }
        let bucket = buckets.entry(key.clone()).or_insert(Bucket {
            tokens: self.capacity,
            updated: now,
        });
        bucket.tokens = self.refilled(*bucket, now);
        bucket.updated = bucket.updated.max(now);
        if bucket.tokens >= 1.0 {
            if take {
                bucket.tokens -= 1.0;
            }
            Ok(())
        } else {
            let wait = ((1.0 - bucket.tokens) * self.refill_ms).ceil();
            Err(Duration::from_millis(wait as u64))
        }
    }

    fn refilled(&self, bucket: Bucket, now: i64) -> f64 {
        let elapsed = now.saturating_sub(bucket.updated).max(0) as f64;
        (bucket.tokens + elapsed / self.refill_ms).min(self.capacity)
    }

    /// Frees room for one more key.
    fn evict(&self, buckets: &mut HashMap<K, Bucket>, now: i64) {
        buckets.retain(|_, bucket| self.refilled(*bucket, now) < self.capacity);
        while buckets.len() >= self.max_keys {
            let fullest = buckets
                .iter()
                .max_by(|a, b| {
                    self.refilled(*a.1, now)
                        .total_cmp(&self.refilled(*b.1, now))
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
        assert!(limiter.check(&"a", ts(500)).is_err());
        assert_eq!(limiter.take(&"b", ts(0)), Ok(()), "keys are independent");
        assert_eq!(limiter.take(&"a", ts(1_000)), Ok(()));
        assert!(limiter.take(&"a", ts(1_000)).is_err());
        limiter.reset(&"a");
        assert_eq!(limiter.take(&"a", ts(1_000)), Ok(()));
    }

    #[test]
    fn check_does_not_consume_or_store() {
        let limiter = RateLimiter::new((1, Duration::from_secs(60)), 10);
        assert_eq!(limiter.check(&1, ts(0)), Ok(()));
        assert_eq!(limiter.len(), 0);
        assert_eq!(limiter.take(&1, ts(0)), Ok(()));
        assert!(limiter.check(&1, ts(0)).is_err());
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
