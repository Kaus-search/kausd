//! Search request and response shapes.

use crate::query::Query;
use crate::value::Value;
use crate::DocId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    /// Parameters visible to ranking and filter expressions.
    #[serde(default)]
    pub params: BTreeMap<String, Value>,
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
}

fn match_all() -> Query {
    Query::MatchAll
}
fn default_size() -> usize {
    10
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
pub struct Collapse {
    pub field: String,
    #[serde(default)]
    pub inner_hits: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Aggregation {
    Terms {
        field: String,
        #[serde(default = "agg_size")]
        size: usize,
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
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FilterBucket {
    pub key: String,
    pub query: crate::query::Query,
}
fn agg_size() -> usize {
    10
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RangeBucket {
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub from: Option<f64>,
    #[serde(default)]
    pub to: Option<f64>,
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
