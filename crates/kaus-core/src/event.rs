//! The write log. Every mutation in Kaus is an event appended to an ordered log and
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
    },
    Delete {
        id: DocId,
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
