//! Traits the storage crates implement. Everything above them is written against
//! these, so an implementation can be swapped without touching the query path.

use crate::event::{Checkpoint, CounterOp};
use crate::value::Value;
use crate::{DocId, Result, Version};

/// In-place columnar store for fast-changing numbers and small sets.
///
/// Implementations must make `get` cheap enough to call once per candidate
/// document per query: this is read inside the scoring loop.
pub trait CounterStore: Send + Sync {
    fn apply(&self, id: &DocId, ops: &[CounterOp]) -> Result<()>;
    fn get(&self, id: &DocId, name: &str) -> Value;
    /// Whether this document has a counter record at all -- that is, whether
    /// anything has ever been written for the id.
    ///
    /// The write path needs this to answer "created or updated", and asking
    /// for one named counter cannot: a declared counter with a default reads
    /// the same on a row that exists and on one that does not.
    fn has(&self, id: &DocId) -> bool;
    /// Every declared counter for one document, each resolved exactly as
    /// [`CounterStore::get`] resolves it, so a read of the whole record and a
    /// read of one counter can never disagree.
    ///
    /// A document with no record still gets the declared counters at their
    /// defaults, because that is what a query scoring it would see. Use
    /// [`CounterStore::has`] to tell that case apart.
    fn all_for(&self, id: &DocId) -> std::collections::BTreeMap<String, Value>;
    fn remove(&self, id: &DocId) -> Result<()>;
    /// Point-in-time view, so a query sees a consistent set of counters even
    /// while writes continue.
    fn snapshot_view(&self) -> Box<dyn CounterView>;
    fn persist(&self, dir: &std::path::Path) -> Result<()>;
    fn restore(dir: &std::path::Path) -> Result<Self>
    where
        Self: Sized;
}

/// A frozen read view of the counter store.
pub trait CounterView: Send + Sync {
    fn get(&self, id: &DocId, name: &str) -> Value;
}

/// Versioned record store: immediately consistent reads, outside the index.
pub trait DocStore: Send + Sync {
    fn get(&self, id: &DocId) -> Result<Option<(Version, serde_json::Value)>>;
    fn mget(&self, ids: &[DocId]) -> Result<Vec<Option<(Version, serde_json::Value)>>>;
    /// The place in the write log of the write that comes next. A document it
    /// makes takes its version from that. See [`crate::version`].
    fn writing_at(&self, offset: crate::LogOffset);

    /// `if_version`: `None` upserts, `Some(0)` requires the document be absent,
    /// `Some(v)` requires the current version to be `v`, as
    /// [`crate::version::check`] reads it.
    fn put(
        &self,
        id: &DocId,
        value: serde_json::Value,
        if_version: Option<Version>,
    ) -> Result<Version>;
    fn delete(&self, id: &DocId) -> Result<bool>;
    fn count(&self) -> usize;
    fn persist(&self, dir: &std::path::Path) -> Result<()>;

    /// Whether a snapshot needs this store's contents.
    ///
    /// `false` means the store is a cache over something else that is being
    /// snapshotted anyway -- a bounded document store over the index, which
    /// carries every document's body and version -- so there is nothing here
    /// that would not be recovered without it.
    ///
    /// A snapshot **skips** such a store rather than calling `persist` and
    /// failing. The distinction matters: `persist` still refuses, because a
    /// caller that explicitly asks a cache for a complete snapshot is asking
    /// for a file that will look complete and will not be. But the snapshot
    /// path is not that caller, and an aborted snapshot would leave the index
    /// unsnapshotted too -- turning a memory setting into a durability
    /// regression.
    fn needs_snapshot(&self) -> bool {
        true
    }

    fn restore(dir: &std::path::Path) -> Result<Self>
    where
        Self: Sized;
}

/// Consistent snapshot of every store plus the log position.
pub trait Snapshotter: Send + Sync {
    fn snapshot(&self, checkpoint: &Checkpoint) -> Result<String>;
    fn restore_latest(&self) -> Result<Option<Checkpoint>>;
    fn list(&self) -> Result<Vec<String>>;
}

/// What a ranking or filter expression can see while scoring one document.
/// Implemented by the search layer; consumed by compiled expressions.
pub trait EvalContext {
    /// A fast field on the current document.
    fn field(&self, name: &str) -> Value;
    /// A counter on the current document.
    fn counter(&self, name: &str) -> Value;
    /// A request parameter.
    fn param(&self, name: &str) -> Value;
    /// BM25 score of the inner query for this document.
    fn score(&self) -> f64;
    /// Wall clock in epoch milliseconds, fixed for the whole request so every
    /// document in one response is scored against the same instant.
    fn now_ms(&self) -> i64;
}
