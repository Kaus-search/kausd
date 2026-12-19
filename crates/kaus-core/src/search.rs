//! Search request and response shapes.

use crate::query::Query;
use crate::value::Value;
use crate::DocId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchRequest {
    pub index: String,
    #[serde(default = "match_all")]
    pub query: Query,
    #[serde(default)]
    pub from: usize,
    #[serde(default = "default_size")]
    pub size: usize,
    #[serde(default)]
    pub sort: Vec<SortKey>,
    #[serde(default)]
    pub collapse: Option<Collapse>,
    #[serde(default)]
    pub aggs: BTreeMap<String, Aggregation>,
    /// Fields to return. Empty returns the whole stored source.
    #[serde(default)]
    pub source: Vec<String>,
    /// Fields to leave out, applied after `source`.
    ///
    /// Elasticsearch's `_source.excludes`. Separate from `source` rather than
    /// folded into it because the two compose: `includes` narrows and then
    /// `excludes` removes, and a field named in both is excluded.
    #[serde(default)]
    pub source_exclude: Vec<String>,
    /// Parameters visible to ranking and filter expressions.
    #[serde(default)]
    pub params: BTreeMap<String, Value>,
    /// A second ranking phase over the survivors of the first.
    #[serde(default)]
    pub rerank: Option<Rerank>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub track_total_hits: bool,
    /// Routing key, sending this search to the one shard that can hold the
    /// matching documents instead of asking all of them.
    ///
    /// Only meaningful on a sharded index, and only correct when the query
    /// genuinely cannot match documents on other shards -- it is an assertion
    /// by the caller, not a filter. A routed search is a single-index search:
    /// it costs what the unsharded engine costs and supports everything the
    /// unsharded engine supports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<String>,
    /// Open or continue a point-in-time cursor for deep iteration.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Return the matching fragment of a field, not just the hit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highlight: Option<Highlight>,
}

fn match_all() -> Query {
    Query::MatchAll
}
fn default_size() -> usize {
    10
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SortKey {
    /// Field name, `_score`, or `_expr` with `expr` set.
    pub field: String,
    #[serde(default)]
    pub desc: bool,
    /// Expression source when `field == "_expr"`.
    #[serde(default)]
    pub expr: Option<String>,
    /// Where documents missing the field sort.
    #[serde(default)]
    pub missing_last: bool,
}

/// Keep only the best documents per group. `inner_hits` additionally returns the
/// next best few within each group.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Collapse {
    pub field: String,
    #[serde(default)]
    pub inner_hits: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Aggregation {
    Terms {
        field: String,
        #[serde(default = "agg_size")]
        size: usize,
        /// Aggregations run over the documents in each bucket.
        ///
        /// Empty -- the usual case -- keeps the whole-segment fast path,
        /// which counts terms off the column without visiting documents.
        /// Sub-aggregations need the documents, so declaring any turns that
        /// path off for this aggregation, and the cost is visible in the
        /// shape of the request rather than hidden.
        #[serde(default)]
        aggs: BTreeMap<String, Aggregation>,
    },
    Range {
        field: String,
        ranges: Vec<RangeBucket>,
    },
    /// Exact distinct count. Kaus has the whole dataset locally, so there is no
    /// reason to approximate.
    Cardinality {
        field: String,
    },
    ValueCount {
        field: String,
    },
    Stats {
        field: String,
    },
    /// Approximate percentiles. The rank is exact; the value is rounded to
    /// the bucket it fell in, within a published relative error. Everything
    /// else here is exact, but an exact percentile needs every value kept
    /// until the end, which is the unbounded growth this engine avoids.
    Percentiles {
        field: String,
        #[serde(default = "default_percents")]
        percents: Vec<f64>,
    },
    /// Counts per fixed-width time bucket, keyed by the bucket's start in
    /// epoch milliseconds.
    ///
    /// Only fixed widths. A calendar month is 28 to 31 days and a calendar
    /// year is 365 or 366, so a `calendar_interval` needs a civil calendar and
    /// a time zone to be correct; Kaus does not have one and refuses the
    /// request by name rather than quietly rounding a month to 30 days.
    DateHistogram {
        field: String,
        /// Bucket width in milliseconds. Must be positive.
        interval_ms: i64,
        /// `0` fills the gaps between the first and last non-empty bucket, as
        /// Elasticsearch does, because a chart with a missing Tuesday draws a
        /// line from Monday to Wednesday and hides the outage. `1` returns
        /// only the buckets that hold something.
        #[serde(default)]
        min_doc_count: u64,
    },
    Filter {
        query: Box<crate::query::Query>,
        #[serde(default)]
        aggs: BTreeMap<String, Aggregation>,
    },
    /// Several named `filter` buckets over one pass of the matching
    /// documents. A document may land in more than one: these are
    /// independent predicates, not a partition.
    Filters {
        /// Ordered, because Elasticsearch's anonymous form (`filters` given
        /// as a list) answers with a list in the order asked for, and a map
        /// would lose that.
        buckets: Vec<FilterBucket>,
        #[serde(default)]
        aggs: BTreeMap<String, Aggregation>,
        /// The anonymous form answers `buckets` as an array rather than an
        /// object, and the client decides which is which by position.
        #[serde(default)]
        anonymous: bool,
    },
    /// The best documents in a bucket, rather than a number about them.
    ///
    /// Every other aggregation here reduces documents to a figure. This one
    /// keeps the documents, which is what "the three newest per category"
    /// needs and what a second query per bucket does badly: N+1 round trips,
    /// and the bucket and its documents no longer see the same instant.
    ///
    /// Ordered the way a search with no `sort` is ordered -- score
    /// descending, document id breaking ties. An explicit sort inside
    /// `top_hits` is refused rather than ignored, because a request that
    /// asked for the newest and silently got the best-scoring is wrong in a
    /// way the caller cannot see.
    TopHits {
        #[serde(default = "top_hits_size")]
        size: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilterBucket {
    pub key: String,
    pub query: crate::query::Query,
}
fn agg_size() -> usize {
    10
}

/// Elasticsearch's default for `top_hits`, which is 3 rather than the 10 a
/// `terms` aggregation defaults to. Documents inside a bucket are far more
/// expensive than counts, and this multiplies by the bucket count.
fn top_hits_size() -> usize {
    3
}

/// Elasticsearch's defaults, so a request that names none gets the same set.
fn default_percents() -> Vec<f64> {
    vec![1.0, 5.0, 25.0, 50.0, 75.0, 95.0, 99.0]
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RangeBucket {
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub from: Option<f64>,
    #[serde(default)]
    pub to: Option<f64>,
}

/// A second ranking pass over the top of the first.
///
/// Ranking is otherwise one pass: every matching document pays the full cost
/// of the ranking expression, whether or not it could plausibly win. A
/// `rerank` block splits that -- the query ranks everything cheaply, the top
/// `window` of those are re-scored with `expr`, and the requested page is cut
/// from the result.
///
/// # What this does not do
///
/// **The second phase cannot recover a document the first phase discarded.**
/// If the document that `expr` would have ranked first did not make the first
/// phase's `window`, it is not in the answer and nothing says so. That is the
/// trade the phase split is: an exact ranking over the whole match set costs
/// the expensive expression on every match, which is the cost this exists to
/// avoid. A `window` well above `from + size` buys back most of the risk; a
/// `window` equal to it buys none, because then the first phase has already
/// chosen the page.
///
/// It is a per-shard phase. On a sharded index each shard reranks its own
/// window and the coordinator merges the results; there is no third phase
/// over the merged set, so an expression whose value depends on documents
/// from other shards is not supported.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rerank {
    /// The expression that re-scores a survivor. `score()` is the first
    /// phase's score, so `score() * saturation(counter("likes"), 50.0)`
    /// refines rather than replaces.
    pub expr: String,
    /// How many documents the first phase passes to the second, per shard.
    ///
    /// Clamped up to `from + size`, because a window smaller than the page
    /// would mean the second phase could not fill it.
    pub window: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hit {
    pub id: DocId,
    pub score: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<BTreeMap<String, Value>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sort_values: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inner_hits: Vec<Hit>,
    /// Per field, the fragments that matched, with the matched terms wrapped.
    /// A field with no fragment is absent rather than present and empty: the
    /// caller falls back to the source, which is what every client does.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub highlight: BTreeMap<String, Vec<String>>,
}

/// What to highlight, and how.
///
/// Elasticsearch's `highlight` block has a long tail of options. This is the
/// subset that changes the output rather than the renderer, and anything else
/// is refused by the translator rather than accepted and ignored -- a
/// highlight that silently dropped `number_of_fragments` would return one
/// fragment where the caller asked for five and look like a bug in their code.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Highlight {
    /// Field name to its settings, in request order.
    pub fields: BTreeMap<String, HighlightField>,
    /// Opening tag. Elasticsearch's default is `<em>`.
    #[serde(default = "default_pre_tag")]
    pub pre_tag: String,
    #[serde(default = "default_post_tag")]
    pub post_tag: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HighlightField {
    /// Longest fragment to return, in characters. Elasticsearch counts this in
    /// characters too, though it calls it `fragment_size`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fragment_size: Option<usize>,
}

fn default_pre_tag() -> String {
    "<em>".to_string()
}

fn default_post_tag() -> String {
    "</em>".to_string()
}

impl Default for Highlight {
    fn default() -> Self {
        Highlight {
            fields: BTreeMap::new(),
            pre_tag: default_pre_tag(),
            post_tag: default_post_tag(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SearchResponse {
    pub took_ms: u64,
    pub total: usize,
    /// True when the deadline cut the search short. Results are partial, matching
    /// how callers of other engines expect a timeout to behave.
    #[serde(default)]
    pub timed_out: bool,
    pub hits: Vec<Hit>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub aggs: BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}
