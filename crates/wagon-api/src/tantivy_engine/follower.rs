//! The loop a follower runs to keep up with the leader.
//!
//! There is no conversation between the two. The leader appends to the log and
//! the follower reads it, which is the whole protocol: no heartbeat, no
//! handshake, nothing to get out of step. A follower that falls behind catches
//! up by reading faster, and one that was switched off catches up by reading
//! from where its checkpoint says it stopped.
//!
//! The same code applies the same events in the same order as the leader did,
//! so the two agree without ever having compared notes. That is the property
//! being bought by making a follower a *reader of the log* rather than a
//! recipient of the leader's output.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use wagon_core::Result;
use wagon_ingest::write_log::WriteLog;
use wagon_ingest::Writer;

/// How many events one read asks for. Large enough to catch up at a useful
/// rate, small enough that a follower restarting far behind does not hold an
/// unbounded slice of the log in memory.
const BATCH: usize = 1024;

/// How long to wait after an empty read before asking again.
///
/// A Kafka fetch already blocks on the broker for up to half a second, so this
/// is only the pause after that returns nothing, and only matters for a local
/// log where the read does not block at all.
const IDLE: Duration = Duration::from_millis(200);

/// How long to wait after a failed read.
///
/// Longer than `IDLE`, because the likely causes -- a broker restarting, a
/// partition moving -- take seconds, and retrying hard would turn one broker's
/// bad minute into every follower's.
const AFTER_ERROR: Duration = Duration::from_secs(2);

/// Follows one index's log and applies what it finds.
pub struct Follower {
    stop: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
    /// Offset the follower has applied up to, for `/readyz` and for metrics.
    applied: Arc<AtomicU64>,
}

impl Follower {
    /// Start following `log` from `from`, applying through `writer`.
    pub fn start(
        index: String,
        // Owned, not `&'static str`: an index with several write streams names
        // each stream's log separately, and those names are built at open time
        // rather than being constants.
        source_name: String,
        log: WriteLog,
        writer: Arc<Writer>,
        from: u64,
    ) -> Self {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let applied = Arc::new(AtomicU64::new(from));

        let thread_stop = Arc::clone(&stop);
        let thread_applied = Arc::clone(&applied);
        let handle = std::thread::Builder::new()
            .name(format!("wagon-follow-{index}"))
            .spawn(move || {
                let mut next = from;
                loop {
                    if stopped(&thread_stop, Duration::ZERO) {
                        return;
                    }

                    let wait = match read_and_apply(&source_name, &log, &writer, next) {
                        Ok(None) => IDLE,
                        // The cursor is the log's own offset, never a count of
                        // what was applied. `apply_batch` skips what the
                        // snapshot already covers, so advancing by the applied
                        // count would re-read the same records forever.
                        Ok(Some(through)) => {
                            next = through + 1;
                            thread_applied.store(next, Ordering::Relaxed);
                            // Straight back for more: being behind is the one
                            // state a follower should leave quickly.
                            Duration::ZERO
                        }
                        Err(e) => {
                            // Logged, not fatal. A follower that exits on a
                            // transient read error is a replica that silently
                            // stops replicating, which is worse than one that
                            // is noisy about retrying.
                            tracing::warn!(
                                %index, next, error = %e,
                                "follower could not read the log; retrying"
                            );
                            AFTER_ERROR
                        }
                    };

                    if wait > Duration::ZERO && stopped(&thread_stop, wait) {
                        return;
                    }
                }
            })
            .expect("spawn follower thread");

        Follower {
            stop,
            handle: Some(handle),
            applied,
        }
    }

    /// Offset this follower has applied up to.
    pub fn applied(&self) -> u64 {
        self.applied.load(Ordering::Relaxed)
    }
}

impl Drop for Follower {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.stop;
            *lock.lock().expect("follower stop lock") = true;
            cv.notify_all();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Wait up to `d`, returning whether a stop was asked for.
fn stopped(stop: &Arc<(Mutex<bool>, Condvar)>, d: Duration) -> bool {
    let (lock, cv) = &**stop;
    let mut flag = lock.lock().expect("follower stop lock");
    if *flag {
        return true;
    }
    if d > Duration::ZERO {
        let (next, _) = cv.wait_timeout(flag, d).expect("follower stop wait");
        flag = next;
    }
    *flag
}

/// One read, applied. Returns the offset of the last record read, or `None`
/// when there was nothing to read.
///
/// The *last offset read* rather than a count, because the caller's cursor has
/// to follow the log's numbering and not this node's progress through it.
fn read_and_apply(
    source_name: &str,
    log: &WriteLog,
    writer: &Writer,
    from: u64,
) -> Result<Option<u64>> {
    let batch = log.read_from(source_name, from, BATCH)?;
    let Some(last) = batch.last() else {
        return Ok(None);
    };
    let through = last.offset;
    writer.apply_batch(&batch)?;
    // Applying is not the same as being searchable. Without this the follower
    // holds every event the leader sent and can find none of them, which from
    // outside is indistinguishable from replication not working at all -- and
    // it is quiet, because the node is healthy, caught up, and wrong.
    //
    // `commit_now` rather than `maybe_commit`: a follower has no write path to
    // drive the cadence, so a batch that arrives during a lull would sit
    // uncommitted until the next one happened along.
    writer.commit_now()?;
    Ok(Some(through))
}
