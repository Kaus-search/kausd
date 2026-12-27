//! Shared contracts for every Wagon crate.
//!
//! This crate holds the types and traits that cross crate boundaries. It has no
//! engine logic and depends only on serde and thiserror, so every other crate can
//! depend on it without a cycle. Changing anything here affects all crates: open an
//! ADR in `docs/adr/` first.

pub mod date;
pub mod doc;
pub mod error;
pub mod event;
pub mod former_name;
pub mod fsutil;
pub mod limits;
pub mod names;
pub mod query;
pub mod schema;
pub mod search;
pub mod stats;
pub mod store;
pub mod suggest;
pub mod value;
pub mod version;

pub use doc::Document;
pub use error::{Result, WagonError};
pub use event::{CounterOp, Epoch, UpdateOp, WriteEvent, WriteOp};
pub use query::Query;
pub use schema::{FieldDef, FieldType, IndexSchema};
pub use search::{Aggregation, Collapse, Hit, SearchRequest, SearchResponse, SortKey};
pub use value::Value;

/// Document identifier. Always a string at the API boundary, whatever the source type.
pub type DocId = String;
/// Monotonic version for optimistic concurrency in the document store. See
/// [`version`] for what it is made of: it is not the number a client is shown.
pub type Version = u64;
/// Position in the write log. Snapshots record this so replay resumes exactly.
pub type LogOffset = u64;
