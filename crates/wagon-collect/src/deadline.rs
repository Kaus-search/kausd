//! The request deadline every collector honours.
//!
//! A search that runs past `timeout_ms` stops where it is and the response carries
//! `timed_out: true` with whatever was collected. That is how callers of the
//! Elasticsearch family expect a timeout to behave, and migrations depend on it:
//! a deadline returns partial results, it does not return an error.
//!
//! The clock is read once every [`DEFAULT_CHECK_EVERY`] documents, not per document.
//! `Instant::now` is a vDSO call on Linux and a `mach_absolute_time` on macOS; at a
//! few nanoseconds each it is not free when the inner loop costs tens of nanoseconds,
//! and reading it per document would show up in the p99 the deadline exists to protect.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Documents between two readings of the clock.
pub const DEFAULT_CHECK_EVERY: u32 = 1024;

/// A shared request deadline. One per search, cloned into every segment collector
/// behind an `Arc`, so the first segment to run out of time stops the others.
#[derive(Debug)]
pub struct Deadline {
    start: Instant,
    limit: Option<Duration>,
    check_every: u32,
    expired: AtomicBool,
}

impl Deadline {
    /// A deadline `timeout_ms` from now. `None` never expires.
    ///
    /// `Some(0)` is a deadline that has already passed: the first check stops the
    /// search, which is the honest reading of a zero budget.
    pub fn new(timeout_ms: Option<u64>) -> Self {
        Deadline {
            start: Instant::now(),
            limit: timeout_ms.map(Duration::from_millis),
            check_every: DEFAULT_CHECK_EVERY,
            expired: AtomicBool::new(false),
        }
    }

    /// Never expires.
    pub fn unbounded() -> Self {
        Deadline::new(None)
    }

    /// Same as [`Deadline::new`] but reads the clock every `check_every` documents.
    /// Exposed so tests can make expiry deterministic; production code wants the
    /// default.
    pub fn with_check_every(timeout_ms: Option<u64>, check_every: u32) -> Self {
        Deadline {
            check_every: check_every.max(1),
            ..Deadline::new(timeout_ms)
        }
    }

    /// Documents between clock reads.
    pub fn check_every(&self) -> u32 {
        self.check_every
    }

    /// Whether the deadline has already been found to have passed. A relaxed atomic
    /// load: cheap enough for the inner loop, and a one-document lag in seeing
    /// another segment's verdict costs nothing.
    pub fn is_expired(&self) -> bool {
        self.expired.load(Ordering::Relaxed)
    }

    /// Read the clock and latch the verdict. Returns the new value.
    pub fn check(&self) -> bool {
        if self.expired.load(Ordering::Relaxed) {
            return true;
        }
        match self.limit {
            Some(limit) if self.start.elapsed() >= limit => {
                self.expired.store(true, Ordering::Relaxed);
                true
            }
            _ => false,
        }
    }

    /// Milliseconds since the request started.
    pub fn elapsed_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    /// Whether a timeout was requested at all.
    pub fn is_bounded(&self) -> bool {
        self.limit.is_some()
    }
}

/// Per-segment document counter that decides when to read the clock.
///
/// Each segment collector owns one, so the counter is a plain `u32` in a local
/// rather than a contended atomic.
#[derive(Debug)]
pub struct Ticker {
    since_check: u32,
    check_every: u32,
}

impl Ticker {
    pub fn new(deadline: &Deadline) -> Self {
        Ticker {
            since_check: 0,
            check_every: deadline.check_every(),
        }
    }

    /// Count one document. Returns true when the search should stop.
    #[inline]
    pub fn tick(&mut self, deadline: &Deadline) -> bool {
        self.since_check += 1;
        if self.since_check >= self.check_every {
            self.since_check = 0;
            return deadline.check();
        }
        deadline.is_expired()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unbounded_never_expires() {
        let d = Deadline::unbounded();
        let mut t = Ticker::new(&d);
        for _ in 0..5_000 {
            assert!(!t.tick(&d));
        }
        assert!(!d.is_expired());
        assert!(!d.is_bounded());
    }

    #[test]
    fn zero_budget_expires_at_the_first_check() {
        let d = Deadline::with_check_every(Some(0), 1);
        let mut t = Ticker::new(&d);
        assert!(t.tick(&d));
        assert!(d.is_expired());
    }

    #[test]
    fn clock_is_read_only_every_check_every_documents() {
        let d = Deadline::with_check_every(Some(0), 4);
        let mut t = Ticker::new(&d);
        assert!(!t.tick(&d));
        assert!(!t.tick(&d));
        assert!(!t.tick(&d));
        assert!(t.tick(&d), "fourth document triggers the clock read");
    }
}
