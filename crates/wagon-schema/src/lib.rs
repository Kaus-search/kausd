//! Index schema loading, validation and the live registry.
//!
//! `wagon-core` defines what a schema *is*; this crate decides which schemas are
//! allowed to exist, keeps the ones that do, and writes them down.
//!
//! Wagon declares schemas up front and never infers them from documents (SPEC.md,
//! non-negotiable 2), which means every mistake in a schema is made once, by a
//! human, before any data exists - and can therefore be caught by [`validate`]
//! rather than discovered later as missing search results. The rules, and the
//! reasoning behind each, are documented on [`validate`].
//!
//! ```
//! use wagon_core::schema::{FieldDef, FieldType};
//! use wagon_core::IndexSchema;
//! use wagon_schema::{validate, SchemaRegistry};
//!
//! let schema = IndexSchema {
//!     streaming: None,
//!     name: "posts".into(),
//!     id_field: "id".into(),
//!     fields: vec![FieldDef {
//!         name: "id".into(),
//!         ftype: FieldType::Keyword { lowercase: false },
//!         stored: true,
//!         indexed: true,
//!         fast: false,
//!         multi: false,
//!     }],
//!     counters: vec![],
//!     analyzers: vec![],
//!     commit_interval_ms: 1000,
//!     shards: 1,
//!     routing_field: None,
//!     shard_nodes: None,
//!     placement_version: 0,
//! };
//! validate(&schema).unwrap();
//!
//! let registry = SchemaRegistry::new();
//! registry.create(schema).unwrap();
//! assert_eq!(registry.list(), ["posts"]);
//! ```

pub mod opensearch;
pub mod registry;
pub mod sayt;
pub mod validate;

#[cfg(test)]
mod testutil;

pub use registry::{read_schema, SchemaRegistry, SCHEMA_FILE_EXT};
pub use sayt::{
    sayt_root, sayt_subfields, SAYT_2GRAM_SUFFIX, SAYT_3GRAM_SUFFIX, SAYT_PREFIX_SUFFIX,
    SAYT_SUBFIELD_ANALYZERS,
};
pub use validate::{
    fast_fields, is_fast, is_search_as_you_type, require_fast, validate, validate_shard_count,
    validate_sort_key, MAX_INDEX_NAME_LEN, MAX_SHARDS, MIN_COMMIT_INTERVAL_MS, SORT_EXPR,
    SORT_SCORE,
};
