//! Replication through object storage, instead of node to node.
//!
//! The other mode, in [`crate::replicate`], has the leader push every write
//! to every copy and wait for all of them before answering the client. It
//! buys a replica that is never behind, and it pays for it twice: a write
//! costs a round trip per copy, and a copy is a whole machine holding a
//! whole shard whether or not anyone reads from it.
//!
//! This mode is the trade Quickwit makes. The leader writes its segments to
//! a bucket; everyone else reads them from there. Nothing is pushed and
//! nothing is waited for, so a write costs what a single-node write costs.
//! Durability stops being a property of how many machines hold a copy and
//! becomes a property of the bucket, which is where almost everyone's
//! durability already lives and is cheaper per byte than a replica by a
//! wide margin.
//!
//! What it costs is freshness. A follower is behind by up to the publish
//! interval plus the poll interval, and there is no setting that makes that
//! zero: the whole saving comes from not waiting. A search on a follower
//! can therefore miss a document a search on the leader would find. For
//! logs, metrics, archives and anything else where the question is "what
//! happened" rather than "what is true right now", that is the right trade.
//! For a read-your-write workload it is the wrong one, and the peer mode is
//! there for that.
//!
//! ## What is in the bucket
//!
//! One prefix per shard, and under it one directory per generation, named
//! by the log offset the generation covers, zero-padded so that the
//! lexicographic order a bucket listing gives back is the real order. The
//! newest generation is therefore the last entry of a `list`, and there is
//! no metastore, no separate pointer object and nothing to get out of step
//! with the data: the listing is the metadata.
//!
//! That costs a LIST per poll per shard, which is the design's main running
//! cost and the reason the poll interval is not a second. A pointer object
//! would make it a GET, and would also make it possible for the pointer to
//! name a generation that was never finished. The listing cannot lie,
//! because [`wagon_snapshot::store::SnapshotStore::publish`] does not make a
//! generation visible until it is complete.

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// How a shard this node holds gets its contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Following {
    /// This node leads it: the writes are its own.
    Nobody,
    /// Another node leads it and pushes each write here as it happens.
    Peer(String),
    /// Another node leads it and publishes to a bucket, which this node
    /// reads. It never receives a write directly.
    Object,
}

impl Following {
    pub fn is_follower(&self) -> bool {
        !matches!(self, Following::Nobody)
    }
}

/// The generation id for a shard published at `offset`.
///
/// Zero-padded to twenty digits, which is more than a `u64` can reach, so
/// that ids sort in the order they were made. A bucket listing is sorted
/// lexicographically and nothing else records the order, so an id that
/// sorted wrong would make an older generation look like the newest one and
/// a follower would walk backwards.
pub fn generation_id(offset: u64) -> String {
    format!("gen-{offset:020}")
}

/// The offset a generation id covers, or `None` if it is not one of ours.
///
/// A bucket may hold other things -- a backup written by hand, a directory
/// left by another tool -- and a strict parse is what stops those being
/// restored over a live shard.
pub fn generation_offset(id: &str) -> Option<u64> {
    id.strip_prefix("gen-")?.parse().ok()
}

/// Runs a closure on an interval until dropped.
///
/// Both halves of this mode are a loop that wakes, does one thing, logs
/// whatever went wrong and goes back to sleep, so they are one type. The
/// condvar rather than a sleep is what makes a shutdown immediate instead
/// of up to one interval long, which matters because a node that takes
/// thirty seconds to stop looks like a node that has hung.
pub struct Ticker {
    stop: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Ticker {
    pub fn start<F>(name: &str, interval: Duration, mut tick: F) -> Self
    where
        F: FnMut() + Send + 'static,
    {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let thread_stop = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || loop {
                {
                    let (lock, cv) = &*thread_stop;
                    let mut stopped = lock.lock().expect("ticker lock");
                    if !*stopped {
                        let (guard, _) = cv.wait_timeout(stopped, interval).expect("ticker wait");
                        stopped = guard;
                    }
                    if *stopped {
                        return;
                    }
                }
                tick();
            })
            .map_err(|e| tracing::error!(error = %e, "could not start a replication thread"))
            .ok();
        Ticker { stop, handle }
    }
}

impl Drop for Ticker {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.stop;
            *lock.lock().expect("ticker lock") = true;
            cv.notify_all();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl std::fmt::Debug for Ticker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Ticker")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generations_sort_in_the_order_they_were_made() {
        // The whole scheme rests on this. A bucket listing comes back
        // sorted as text, so if 9 sorted after 10 a follower would restore
        // an older generation over a newer one and lose documents that
        // were already published.
        let mut ids: Vec<String> = [10_u64, 2, 100, 9, 1_000_000, 0]
            .iter()
            .map(|o| generation_id(*o))
            .collect();
        let expected = ids.clone();
        ids.sort();
        let mut by_offset = expected;
        by_offset.sort_by_key(|id| generation_offset(id).unwrap());
        assert_eq!(ids, by_offset);
    }

    #[test]
    fn an_id_round_trips_through_its_offset() {
        for offset in [0_u64, 1, 42, u64::MAX] {
            assert_eq!(generation_offset(&generation_id(offset)), Some(offset));
        }
    }

    #[test]
    fn anything_that_is_not_a_generation_is_not_read_as_one() {
        // A bucket holds whatever anyone has put in it. A backup taken by
        // hand sitting beside the generations must not be restored over a
        // live shard because its name happened to be in the listing.
        for not_ours in [
            "nightly-backup",
            "gen-",
            "gen-abc",
            "gen-12,345",
            "GEN-00000000000000000001",
            "gen-00000000000000000001-copy",
            "",
        ] {
            assert_eq!(generation_offset(not_ours), None, "{not_ours:?}");
        }
    }

    #[test]
    fn a_ticker_stops_without_waiting_out_its_interval() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let runs = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&runs);
        let started = std::time::Instant::now();
        {
            let _t = Ticker::start("test-ticker", Duration::from_millis(20), move || {
                counter.fetch_add(1, Ordering::SeqCst);
            });
            std::thread::sleep(Duration::from_millis(120));
        }
        // Dropping joined the thread. If the stop were a plain sleep this
        // would have taken an extra interval, and on a long interval a
        // shutdown would look like a hang.
        assert!(
            started.elapsed() < Duration::from_millis(600),
            "stopping took {:?}",
            started.elapsed()
        );
        assert!(
            runs.load(Ordering::SeqCst) >= 2,
            "the ticker should have run"
        );
    }
}
