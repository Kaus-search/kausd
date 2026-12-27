//! The write log. Every mutation in Wagon is an event appended to an ordered log and
//! applied by a single writer per index, which is why no path in the engine needs
//! retry-on-conflict.

use crate::value::Value;
use crate::{DocId, LogOffset, Version};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WriteEvent {
    pub offset: LogOffset,
    pub index: String,
    /// Epoch milliseconds the event was accepted.
    pub ts: i64,
    pub op: WriteOp,
    /// Which leadership this event was written under.
    ///
    /// The log is the only thing two nodes share, so it is also the only place
    /// that can settle which of them is allowed to write to it. A leader takes
    /// an epoch when it is promoted and stamps every event with it; an applier
    /// ignores anything stamped older than the newest epoch it has seen.
    ///
    /// A deposed leader that has not yet noticed therefore cannot corrupt
    /// anything. Its events still reach the log -- nothing can stop that, since
    /// the broker offers no fencing of its own -- but every node, including
    /// that leader once it catches up, reads the same order and discards them.
    ///
    /// Defaults to zero, which is what every event written before this field
    /// existed decodes to, and what a single-node deployment leaves it at. A
    /// log of nothing but zeroes fences nothing, which is right: there is only
    /// ever one writer.
    #[serde(default)]
    pub epoch: Epoch,
}

/// Which leadership an event was written under.
///
/// Ordered by `at` first. `at` is the log offset the leader saw when it was
/// promoted, so a later promotion always carries a larger one -- unless two
/// nodes were promoted against the same offset, which is exactly the case
/// worth getting right. `by` breaks that tie.
///
/// It does not matter which of the two wins. It matters enormously that every
/// node picks the same one, and every node will: they are comparing the same
/// pair of values, read from the same log, with the same rule.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Epoch {
    /// Log offset at the moment of promotion.
    #[serde(default)]
    pub at: LogOffset,
    /// Which node was promoted. Only read to break a tie on `at`.
    #[serde(default)]
    pub by: String,
}

impl Epoch {
    /// The epoch of a node that was never promoted, which is every node in a
    /// single-writer deployment.
    pub fn none() -> Self {
        Epoch::default()
    }

    /// Whether anything has claimed leadership at all.
    pub fn is_claimed(&self) -> bool {
        self.at > 0 || !self.by.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WriteOp {
    /// Full document, replacing any existing one with the same id.
    Index {
        doc: crate::doc::Document,
        /// Compare-and-set against the document store's current version, for
        /// the sink that owns a document store. `None` upserts; `Some(0)`
        /// requires creation; `Some(v)` requires the record to be at `v`.
        ///
        /// Carried on `Index` rather than paired with a separate `DocPut` so
        /// that one HTTP write is one log event: two events could be split by
        /// a crash, leaving a document-store record with no index entry.
        #[serde(default)]
        if_version: Option<Version>,
    },
    /// Field-level update. Missing documents are created from `upsert` if given.
    Update {
        id: DocId,
        ops: Vec<UpdateOp>,
        #[serde(default)]
        upsert: Option<crate::doc::Document>,
        /// Compare-and-set against the document store's current version, as
        /// on `Index`. `None` updates whatever is there.
        ///
        /// A read-modify-write driven from outside the server -- read the
        /// document, change a field, write it back -- is only safe if the
        /// write can refuse a record that moved in between. Without this,
        /// two clients that both read version 4 both succeed and the first
        /// one's change is gone, with nothing in either response to say so.
        #[serde(default)]
        if_version: Option<Version>,
    },
    Delete {
        id: DocId,
        /// Compare-and-set against the document store's current version, as
        /// on `Index`. `None` deletes whatever is there.
        #[serde(default)]
        if_version: Option<Version>,
    },

    /// Counter-only change. The hot path: applied in place with no reindex.
    Counters {
        id: DocId,
        ops: Vec<CounterOp>,
    },
    /// Delete everything matching a query. Used for retention.
    DeleteByQuery {
        query: crate::query::Query,
    },
    /// Document-store write, outside the inverted index.
    DocPut {
        id: DocId,
        value: serde_json::Value,
        /// `None` to upsert; `Some(0)` to require creation; `Some(v)` for
        /// compare-and-set against version `v`.
        #[serde(default)]
        if_version: Option<Version>,
    },
    DocDelete {
        id: DocId,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UpdateOp {
    Set {
        field: String,
        value: Value,
    },
    /// Set only when the field is currently absent or null.
    SetIfAbsent {
        field: String,
        value: Value,
    },
    Unset {
        field: String,
    },
    Incr {
        field: String,
        by: f64,
    },
    /// Append to a multi-valued field, skipping values already present.
    AppendUnique {
        field: String,
        values: Vec<Value>,
    },
    RemoveValues {
        field: String,
        values: Vec<Value>,
    },
    /// Keep at most `max` values, dropping the oldest first.
    Trim {
        field: String,
        max: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CounterOp {
    Set {
        name: String,
        value: f64,
    },
    Incr {
        name: String,
        by: f64,
    },
    AddToSet {
        name: String,
        values: Vec<i64>,
    },
    RemoveFromSet {
        name: String,
        values: Vec<i64>,
    },
    /// Bound a set's size, dropping the oldest entries.
    TrimSet {
        name: String,
        max: usize,
    },
}

/// Durable position of every applied log, written into each snapshot so a restored
/// replica resumes at exactly the right place.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Checkpoint {
    /// Source name (topic or WAL) to the next offset to read.
    pub offsets: BTreeMap<String, LogOffset>,
    pub taken_at: i64,
}
