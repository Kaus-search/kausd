//! Query AST to Tantivy query compilation.
//!
//! [`compile`] turns a `wagon_core::Query` into a `tantivy::query::Query` against
//! one index, using a [`QueryCtx`] that carries everything compilation needs: the
//! declared schema, the Wagon-name → Tantivy-field map, the index's tokenizer
//! manager, the request's params, a point-in-time counter view and the request's
//! fixed `now_ms`.
//!
//! # Guarantees
//!
//! * Every variant of `wagon_core::Query` is handled. There is no fallthrough.
//! * User input never panics the compiler. Unknown fields, uncoercible values,
//!   malformed patterns and expressions that will not compile all come back as
//!   `WagonError::Query` or `WagonError::Expr`.
//! * Patterns are length-capped before they reach an automaton compiler, and
//!   wildcard patterns are regex-escaped except for `*` and `?`, so a hostile
//!   pattern is an error rather than a hang.
//!
//! # Things worth knowing before you debug a result set
//!
//! * **`term` is not analysed.** On a text field it looks up the literal you
//!   gave, which is usually not what the analyzer produced. Use `match`.
//! * **An integer offered to a keyword field matches the keyword `"123"`.** The
//!   coercion is deliberate: JSON callers send numbers for string ids
//!   constantly, and the indexing side applies the same rule.
//! * **Keyword ranges compare lexicographically**, byte by byte over UTF-8, so
//!   `"9" <= x` excludes `"10"`. **Date ranges are second-granular**, because
//!   Tantivy truncates indexed date terms to whole seconds.
//! * **An empty `terms` list matches nothing.**
//! * **`filter` clauses score zero**, by construction, while `must` clauses score
//!   normally.
//! * **`script_filter` contributes no score either**; matching documents score 0.

mod coerce;
mod compile;
mod ctx;
mod fuzzy;
mod guarded;
pub mod highlight;
pub mod knn;
mod patterns;
mod script;
mod sloppy_phrase;
pub mod suggest;
mod terms_bitmap;
mod text;

#[cfg(test)]
mod tests;

pub use compile::compile;
pub use ctx::{Counters, QueryCtx};
pub use guarded::explain;
pub use highlight::DEFAULT_FRAGMENT_SIZE;
// Field resolution is owned by wagon-index; re-exported so callers of `compile`
// need only one import.
pub use wagon_index::{FieldMap, MappedField, SubField};
// The graph moved to wagon-index, because the segment that owns it is written
// there and a crate cannot build something that lives downstream of it. The
// re-export keeps `wagon_query::hnsw::..` -- the path the recall suite and the
// docs both name -- pointing at it.
pub use patterns::{escape_regex, prefix_to_regex, wildcard_to_regex, MAX_PATTERN_LEN};
pub use script::{ScriptQuery, ScriptRole, ScriptRuntime};
pub use terms_bitmap::{TermsBitmapQuery, TERMS_BITMAP_THRESHOLD};
pub use wagon_index::hnsw;
