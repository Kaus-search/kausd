//! A request budget per caller.
//!
//! Wagon will happily spend every core on whoever asks hardest. The cost
//! limits next door bound what one request may do; this bounds how many of
//! them one caller may send, which is the other half -- a thousand cheap
//! requests a second from one misconfigured client is as effective at
//! starving everyone else as one expensive one.
//!
//! A token bucket per caller: tokens refill at a steady rate and a request
//! spends one. The burst is what accumulates while a caller is quiet, so a
//! client that is idle and then sends twenty requests at once is not
//! punished for the shape of its traffic, only for its average.
//!
//! Off unless `--rate-limit-rps` is set. The right number depends entirely
//! on the deployment, and a default that guessed wrong would turn working
//! clusters into ones returning 429 after an upgrade.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

/// Stop the map growing without bound when every request has a new key --
/// which is what a flood from many addresses looks like.
const MAX_BUCKETS: usize = 65_536;

struct Bucket {
    tokens: f64,
    last: Instant,
}

pub struct RateLimiter {
    rps: f64,
    burst: f64,
    buckets: Mutex<HashMap<String, Bucket>>,
}

impl RateLimiter {
    /// No limit. The default.
    pub fn off() -> Arc<Self> {
        Arc::new(RateLimiter {
            rps: 0.0,
            burst: 0.0,
            buckets: Mutex::new(HashMap::new()),
        })
    }

    /// `rps` requests a second per caller, allowing `burst` in hand.
    pub fn new(rps: u32, burst: u32) -> Arc<Self> {
        Arc::new(RateLimiter {
            rps: rps as f64,
            // A burst below one would refuse the very first request of an
            // idle caller, which is never what anyone configuring this
            // meant.
            burst: (burst.max(1)) as f64,
            buckets: Mutex::new(HashMap::new()),
        })
    }

    pub fn is_off(&self) -> bool {
        self.rps <= 0.0
    }

    /// Spend a token. False means refuse this request.
    pub fn allow(&self, key: &str) -> bool {
        self.allow_at(key, Instant::now())
    }

    /// [`allow`](Self::allow) with the clock passed in, so the refill can be
    /// tested without sleeping through it.
    pub fn allow_at(&self, key: &str, now: Instant) -> bool {
        if self.is_off() {
            return true;
        }
        let mut buckets = self.buckets.lock();

        if !buckets.contains_key(key) && buckets.len() >= MAX_BUCKETS {
            // Drop whatever has had time to refill completely: those callers
            // are at their full allowance, so forgetting them changes
            // nothing about what they may do next.
            buckets.retain(|_, b| {
                let refilled = now.saturating_duration_since(b.last).as_secs_f64() * self.rps;
                b.tokens + refilled < self.burst
            });
            // Everyone is mid-burst. Refuse rather than grow: admitting the
            // request would mean an attacker with many keys gets an
            // unbounded map, which is the resource this is protecting.
            if buckets.len() >= MAX_BUCKETS {
                return false;
            }
        }

        let bucket = buckets.entry(key.to_string()).or_insert(Bucket {
            tokens: self.burst,
            last: now,
        });
        let elapsed = now.saturating_duration_since(bucket.last).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * self.rps).min(self.burst);
        bucket.last = now;

        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// How long this caller must wait before a request of theirs can pass,
    /// in whole seconds, for `Retry-After`.
    ///
    /// Derived from the caller's own bucket rather than guessed, so the
    /// header cannot drift away from what the limiter will actually do. It
    /// rounds **up** and never returns zero: `Retry-After` has one-second
    /// resolution and a client that honours it exactly must not come back to
    /// a refusal, so the only safe rounding is the one that waits too long.
    ///
    /// A caller with no bucket -- or a limiter that is off -- gets one
    /// second. Neither should reach here, and one second is the answer that
    /// costs least if one does.
    pub fn retry_after_secs(&self, key: &str) -> u64 {
        self.retry_after_secs_at(key, Instant::now())
    }

    /// [`retry_after_secs`](Self::retry_after_secs) with the clock passed in.
    pub fn retry_after_secs_at(&self, key: &str, now: Instant) -> u64 {
        if self.is_off() {
            return 1;
        }
        let buckets = self.buckets.lock();
        let Some(bucket) = buckets.get(key) else {
            return 1;
        };
        // The same refill `allow_at` would compute, so the two agree about
        // what this caller has.
        let elapsed = now.saturating_duration_since(bucket.last).as_secs_f64();
        let tokens = (bucket.tokens + elapsed * self.rps).min(self.burst);
        let wait = (1.0 - tokens).max(0.0) / self.rps;
        (wait.ceil() as u64).max(1)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.buckets.lock().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn off_allows_everything() {
        let r = RateLimiter::off();
        assert!(r.is_off());
        for _ in 0..10_000 {
            assert!(r.allow("anyone"));
        }
    }

    #[test]
    fn a_burst_is_allowed_and_then_it_is_not() {
        let r = RateLimiter::new(10, 5);
        let t = Instant::now();
        for i in 0..5 {
            assert!(r.allow_at("a", t), "request {i} of the burst should pass");
        }
        assert!(!r.allow_at("a", t), "the sixth should not");
    }

    #[test]
    fn tokens_come_back_at_the_configured_rate() {
        let r = RateLimiter::new(10, 5);
        let t = Instant::now();
        for _ in 0..5 {
            assert!(r.allow_at("a", t));
        }
        assert!(!r.allow_at("a", t));
        // 10 a second means one token every 100ms.
        assert!(!r.allow_at("a", t + Duration::from_millis(50)));
        assert!(r.allow_at("a", t + Duration::from_millis(100)));
        assert!(!r.allow_at("a", t + Duration::from_millis(100)));
        assert!(r.allow_at("a", t + Duration::from_millis(200)));
    }

    #[test]
    fn the_bucket_does_not_fill_past_the_burst() {
        let r = RateLimiter::new(10, 5);
        let t = Instant::now();
        // An hour idle must not buy an hour's worth of requests.
        let later = t + Duration::from_secs(3600);
        for i in 0..5 {
            assert!(r.allow_at("a", later), "request {i} should pass");
        }
        assert!(
            !r.allow_at("a", later),
            "being idle buys the burst and no more"
        );
    }

    #[test]
    fn one_caller_does_not_spend_anothers_budget() {
        let r = RateLimiter::new(10, 2);
        let t = Instant::now();
        assert!(r.allow_at("a", t));
        assert!(r.allow_at("a", t));
        assert!(!r.allow_at("a", t));
        assert!(r.allow_at("b", t), "b has its own bucket");
        assert!(r.allow_at("b", t));
        assert!(!r.allow_at("b", t));
    }

    #[test]
    fn a_burst_of_zero_still_lets_the_first_request_through() {
        let r = RateLimiter::new(1, 0);
        assert!(r.allow_at("a", Instant::now()));
    }

    #[test]
    fn the_map_does_not_grow_without_bound() {
        let r = RateLimiter::new(1_000_000, 1);
        let t = Instant::now();
        // Every request from a new key. Without eviction this is a memory
        // leak an attacker drives.
        for i in 0..(MAX_BUCKETS + 5_000) {
            r.allow_at(&format!("key-{i}"), t);
        }
        assert!(
            r.len() <= MAX_BUCKETS,
            "the bucket map grew to {} past its cap of {MAX_BUCKETS}",
            r.len()
        );
    }

    #[test]
    fn a_full_bucket_is_the_one_evicted() {
        let r = RateLimiter::new(100, 2);
        let t = Instant::now();
        // Fill the map with callers who have spent nothing since.
        for i in 0..MAX_BUCKETS {
            r.allow_at(&format!("idle-{i}"), t);
        }
        // A second later they have all refilled, so a new caller can take a
        // slot rather than being refused.
        assert!(r.allow_at("newcomer", t + Duration::from_secs(1)));
    }
}
