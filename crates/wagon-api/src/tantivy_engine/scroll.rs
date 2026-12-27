//! Scrolls: walking a whole result set a page at a time.
//!
//! OpenSearch's scroll API hands back a `_scroll_id` and keeps the search's
//! point in time on the server, so the walk sees the index as it was when the
//! walk began. Wagon does the same by holding on to the [`wagon_index::IndexReader`]
//! the scroll started with: a reader here is already a point-in-time view, so a
//! scroll is just a reader, a position, and an expiry.
//!
//! This is why scrolls are not built on Wagon's plain cursors. A cursor is
//! stateless and carries no reader, so it refuses to resume once the index has
//! committed -- it cannot promise not to skip or repeat a document. A scroll
//! does not have to refuse, because its reader never moves. The cost is the
//! cost OpenSearch pays too: a held reader keeps its segments on disk until the
//! scroll ends or expires, so scrolls are capped and time-limited.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use wagon_core::{Result, SearchRequest, WagonError};

/// How many scrolls one node will hold open at once. Each one pins the segments
/// its reader was taken with, so this is a bound on disk held against merges,
/// not just on memory.
pub(crate) const MAX_LIVE_SCROLLS: usize = 512;

/// One open scroll.
pub(crate) struct Scroll {
    /// The point in time the walk sees. Held for the scroll's whole life.
    pub reader: wagon_index::IndexReader,
    /// The index the reader came from. Held rather than looked up again per
    /// page, because on a sharded index the name alone no longer says which
    /// one: the scroll is pinned to a single shard and every page has to come
    /// from that same one.
    pub ctx: std::sync::Arc<super::IndexCtx>,
    /// The original request. Re-run for each page with `cursor` moved on.
    pub req: SearchRequest,
    /// Where the next page starts. `None` means the walk reached the end, and
    /// further pages are empty.
    pub cursor: Option<String>,
    /// The total the first page reported, repeated on every later page so a
    /// caller sees one consistent total for the whole walk.
    pub total: usize,
    pub expires: Instant,
}

/// The scrolls this node is holding open.
pub(crate) struct Scrolls {
    live: Mutex<HashMap<String, Scroll>>,
    /// Ids are a per-process salt and a counter. They are handles to state on
    /// this node, not capabilities: this layer has no per-caller authorisation,
    /// so guessing one gains nothing that reissuing the query would not.
    salt: u64,
    next: AtomicU64,
}

impl Scrolls {
    pub fn new() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let boxed = Box::new(0u8);
        let addr = (&*boxed as *const u8) as u64;
        Scrolls {
            live: Mutex::new(HashMap::new()),
            salt: nanos ^ addr.rotate_left(17),
            next: AtomicU64::new(1),
        }
    }

    fn mint(&self) -> String {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        format!("{:016x}{:016x}", self.salt, n)
    }

    /// Open a scroll and return its id.
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        &self,
        reader: wagon_index::IndexReader,
        ctx: std::sync::Arc<super::IndexCtx>,
        req: SearchRequest,
        cursor: Option<String>,
        total: usize,
        ttl: Duration,
    ) -> Result<String> {
        let mut live = self.live.lock().expect("scroll lock");
        drop_expired(&mut live);
        if live.len() >= MAX_LIVE_SCROLLS {
            return Err(WagonError::BadRequest(format!(
                "this node already holds {MAX_LIVE_SCROLLS} open scrolls, which is its \
                 limit; each one pins the index files it started with. Clear scrolls you \
                 have finished with, or let them expire"
            )));
        }
        let id = self.mint();
        live.insert(
            id.clone(),
            Scroll {
                reader,
                ctx,
                req,
                cursor,
                total,
                expires: Instant::now() + ttl,
            },
        );
        Ok(id)
    }

    /// Take a scroll out to use it. It is out of the map while in use, so two
    /// requests cannot walk one scroll at the same time and land on the same
    /// page; the second is told the scroll is not there.
    pub fn check_out(&self, id: &str) -> Result<Scroll> {
        let mut live = self.live.lock().expect("scroll lock");
        drop_expired(&mut live);
        live.remove(id).ok_or_else(|| {
            WagonError::BadRequest(format!(
                "no scroll `{id}` is open here. It may have expired, it may have been \
                 cleared, or another request may be using it right now"
            ))
        })
    }

    /// Put a scroll back after a page, with its position moved on.
    pub fn check_in(&self, id: &str, scroll: Scroll) {
        let mut live = self.live.lock().expect("scroll lock");
        live.insert(id.to_string(), scroll);
    }

    /// Forget a scroll. True if one was there to forget.
    pub fn clear(&self, id: &str) -> bool {
        let mut live = self.live.lock().expect("scroll lock");
        live.remove(id).is_some()
    }

    /// Forget every scroll. Returns how many there were.
    pub fn clear_all(&self) -> usize {
        let mut live = self.live.lock().expect("scroll lock");
        let n = live.len();
        live.clear();
        n
    }
}

/// An expired scroll is dropped on the next call that touches the map. There is
/// no sweeper thread: a scroll costs nothing to hold but the reader it pins, and
/// the next caller is a good enough moment to let that go.
fn drop_expired(live: &mut HashMap<String, Scroll>) {
    let now = Instant::now();
    live.retain(|_, s| s.expires > now);
}
