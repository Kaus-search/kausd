//! Search request and response shapes.

use crate::error::{Result, WagonError};
use crate::query::Query;
use crate::schema::{FieldType, IndexSchema};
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
    /// Resume after these sort values, one per sort key: Elasticsearch's
    /// `search_after`, taken from the last hit's `sort_values`.
    ///
    /// The stateless alternative to `cursor`. It carries no point in time and
    /// no document id, so it works across shards and nodes, and documents that
    /// tie with these values on every key are skipped -- end `sort` with a key
    /// that is unique per document when every document has to be seen.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub search_after: Vec<Value>,
    /// Narrow the hits, and `total`, without narrowing the aggregations: what a
    /// faceted page needs to keep showing the counts of the facets not chosen.
    ///
    /// With aggregations this is two searches, so writes committed between
    /// them can show in one and not the other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_filter: Option<Query>,
    /// Return the matching fragment of a field, not just the hit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highlight: Option<Highlight>,
}

impl SearchRequest {
    /// The first page of `query`, with everything else at its default.
    pub fn new(index: impl Into<String>, query: Query) -> Self {
        SearchRequest {
            index: index.into(),
            query,
            from: 0,
            size: default_size(),
            sort: Vec::new(),
            collapse: None,
            aggs: BTreeMap::new(),
            source: Vec::new(),
            source_exclude: Vec::new(),
            params: BTreeMap::new(),
            rerank: None,
            timeout_ms: None,
            track_total_hits: false,
            routing: None,
            cursor: None,
            search_after: Vec::new(),
            post_filter: None,
            highlight: None,
        }
    }

    /// Refuse a `search_after` that does not describe a position in this
    /// request's order.
    ///
    /// The values come from the caller rather than from a signed token. One
    /// too few, or a number where the key holds text, still compares -- every
    /// document lands on the same side of it, and the page comes back full of
    /// the wrong documents or empty, either of which reads as an answer.
    pub fn check_search_after(&self, schema: &IndexSchema) -> Result<()> {
        if self.search_after.is_empty() {
            return Ok(());
        }
        let refuse = |msg: String| Err(WagonError::BadRequest(msg));
        if self.cursor.is_some() || self.from > 0 {
            return refuse(
                "`search_after` is a position of its own: it cannot be combined with \
                 `cursor` or a non-zero `from`"
                    .into(),
            );
        }
        if self.rerank.is_some() {
            return refuse(
                "`search_after` cannot be combined with `rerank`: the second phase \
                 replaces the scores the position would be compared with"
                    .into(),
            );
        }
        // An empty sort is `_score`, which is one key.
        let keys = self.sort.len().max(1);
        if self.search_after.len() != keys {
            return refuse(format!(
                "`search_after` has {} values and this request sorts on {keys}; pass the \
                 last hit's sort values, one per key",
                self.search_after.len()
            ));
        }
        for (i, value) in self.search_after.iter().enumerate() {
            let name = self.sort.get(i).map_or("_score", |k| k.field.as_str());
            let wants = match name {
                "_id" => "text",
                "_score" | "_expr" => "a number",
                field => match schema.field(field).map(|f| &f.ftype) {
                    Some(FieldType::Keyword { .. } | FieldType::Text { .. }) => "text",
                    Some(FieldType::Bool) => "a boolean",
                    _ => "a number",
                },
            };
            let has = match value {
                // How a hit reports a key its document has no value for.
                Value::Null => continue,
                Value::Str(_) => "text",
                Value::Bool(_) => "a boolean",
                Value::I64(_) | Value::U64(_) | Value::F64(_) | Value::Date(_) => "a number",
                Value::Arr(_) | Value::Obj(_) => "a list or an object",
            };
            if has != wants {
                return refuse(format!(
                    "`search_after` value {} is {has}, and `{name}` sorts on {wants}",
                    i + 1
                ));
            }
        }
        Ok(())
    }

    /// Resolve `post_filter` into searches that do not have one: the search
    /// for the hits, and, when there are aggregations, the search for those.
    #[must_use]
    pub fn split_post_filter(mut self) -> (SearchRequest, Option<SearchRequest>) {
        let Some(filter) = self.post_filter.take() else {
            return (self, None);
        };
        let aggs = (!self.aggs.is_empty()).then(|| SearchRequest {
            aggs: std::mem::take(&mut self.aggs),
            from: 0,
            size: 0,
            sort: Vec::new(),
            search_after: Vec::new(),
            collapse: None,
            rerank: None,
            cursor: None,
            highlight: None,
            ..self.clone()
        });
        self.query = Query::Bool {
            must: vec![self.query],
            should: Vec::new(),
            filter: vec![filter],
            must_not: Vec::new(),
            minimum_should_match: None,
        };
        (self, aggs)
    }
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
        /// Aggregations run over the documents in each bucket.
        #[serde(default)]
        aggs: BTreeMap<String, Aggregation>,
    },
    /// Exact distinct count. Wagon has the whole dataset locally, so there is no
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
    /// The inverse of `percentiles`: the percentage of values at or below each
    /// of these. From the same sketch, so a value is told apart from its
    /// neighbours to the same published relative error.
    PercentileRanks {
        field: String,
        values: Vec<f64>,
    },
    /// Counts per time bucket, keyed by the bucket's start in epoch
    /// milliseconds. Buckets have one width, or are units of the calendar.
    DateHistogram {
        field: String,
        /// Bucket width in milliseconds, for buckets of one width.
        #[serde(default)]
        interval_ms: i64,
        /// Buckets that are calendar units instead, whose lengths differ.
        #[serde(default)]
        calendar: Option<crate::date::CalendarUnit>,
        /// How far ahead of UTC to cut the boundaries, in milliseconds. A
        /// fixed offset and not a time zone: one that observes daylight saving
        /// has two of them, and Wagon carries no table of which applies when.
        #[serde(default)]
        offset_ms: i64,
        /// `0` fills the gaps between the first and last non-empty bucket, as
        /// Elasticsearch does, because a chart with a missing Tuesday draws a
        /// line from Monday to Wednesday and hides the outage. `1` returns
        /// only the buckets that hold something.
        #[serde(default)]
        min_doc_count: u64,
        /// Aggregations run over the documents in each bucket.
        #[serde(default)]
        aggs: BTreeMap<String, Aggregation>,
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
