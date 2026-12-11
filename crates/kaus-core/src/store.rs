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
    /// `if_version`: `None` upserts, `Some(0)` requires the document be absent,
    /// `Some(v)` requires the current version to equal `v`.
    fn put(
        &self,
        id: &DocId,
        value: serde_json::Value,
        if_version: Option<Version>,
    ) -> Result<Version>;
    fn delete(&self, id: &DocId) -> Result<bool>;
    fn count(&self) -> usize;
    fn persist(&self, dir: &std::path::Path) -> Result<()>;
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
