//! Aggregations, computed directly over columnar fast fields.
//!
//! # Why not Tantivy's `aggregation` module
//!
//! Tantivy ships an aggregation engine, and this crate does not use it. Three
//! reasons, in order of weight:
//!
//! 1. **`cardinality` must be exact.** Tantivy's cardinality aggregation is
//!    HyperLogLog++, which is the right answer for a sharded engine holding more
//!    data than one machine can count. Wagon holds the whole dataset locally
//!    (SPEC: "the case where the whole dataset fits on one machine"), so the
//!    distinct values fit in a hash set and an approximation would be a worse
//!    answer bought with nothing. `Aggregation::Cardinality` is documented as exact
//!    in `wagon-core`, and this is where that promise is kept. The cost is memory
//!    proportional to the distinct values seen, which is the trade a local engine
//!    should take.
//! 2. **`filter` nests a Wagon query, not a Tantivy one.** A sub-aggregation tree
//!    under a `filter` would have to round-trip the Wagon query AST through
//!    Tantivy's JSON aggregation DSL, which cannot express `script_filter` at all.
//! 3. **One pass, one slot table.** Aggregating here shares the segment's opened
//!    `SegmentFastFields` and the request deadline with the hit collectors; a second
//!    engine would re-open every column and could not be stopped at the deadline.
//!
//! The cost is that this code owns its own correctness, so every variant is tested
//! against hand-computed numbers, including a multi-valued field.
//!
//! # Multi-valued fields
//!
//! Every value of a document counts. A document with `tags: ["a", "b"]` adds one to
//! the `a` bucket and one to the `b` bucket, counts as two in `value_count`, and
//! contributes both values to `stats` and `cardinality`. A `doc_count` counts
//! documents, whatever the bucket: a document with two values in one bucket is in
//! it once.
//!
//! # Output shapes
//!
//! ```text
//! terms        {"buckets": [{"key": k, "doc_count": n}, ...], "sum_other_doc_count": n}
//! range        {"buckets": [{"key": s, "from": f, "to": t, "doc_count": n}, ...]}
//! cardinality  {"value": n}
//! value_count  {"value": n}
//! stats        {"count": n, "min": x, "max": y, "sum": s, "avg": a}
//! filter       {"doc_count": n, "<sub-agg name>": {...}, ...}
//! ```

use crate::candidate::{BoundedTop, Candidate};
use crate::deadline::Deadline;
use crate::drive::drive_segment;
use crate::eval::{EvalEnv, SegmentEval};
use crate::fields::{self, AggKey, FastColumn, SegKey, SegmentFastFields};
use crate::filter::{DocPredicate, FastFieldPredicate, PredicateFactory};
use crate::sort::CompiledSort;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tantivy::collector::{Collector, SegmentCollector};
use tantivy::query::Weight;
use tantivy::{SegmentOrdinal, SegmentReader};
use wagon_core::search::{Aggregation, RangeBucket};
use wagon_core::{Result, WagonError};

/// Running min/max/sum/count over the values of one field.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct StatsAcc {
    pub count: u64,
    #[serde(with = "fields::f64_bits")]
    pub min: f64,
    #[serde(with = "fields::f64_bits")]
    pub max: f64,
    #[serde(with = "fields::f64_bits")]
    pub sum: f64,
}

impl Default for StatsAcc {
    /// Empty, with the identities for min and max rather than zero.
    ///
    /// Zero is a real value a field can hold, so starting there would need a
    /// "have I seen anything yet" test on every value to tell an initial zero
    /// from a measured one. Starting at the infinities removes the test, and
    /// `count` already says whether anything was seen.
    fn default() -> Self {
        StatsAcc {
            count: 0,
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
            sum: 0.0,
        }
    }
}

impl StatsAcc {
    #[inline]
    fn push(&mut self, v: f64) {
        self.min = self.min.min(v);
        self.max = self.max.max(v);
        self.count += 1;
        self.sum += v;
    }

    fn merge(&mut self, other: &StatsAcc) {
        if other.count == 0 {
            return;
        }
        if self.count == 0 {
            *self = *other;
            return;
        }
        self.min = self.min.min(other.min);
        self.max = self.max.max(other.max);
        self.count += other.count;
        self.sum += other.sum;
    }

    fn to_json(self) -> serde_json::Value {
        if self.count == 0 {
            // No values: count and sum are facts, the rest are undefined. Null is
            // what the engines callers are migrating from return here.
            return json!({"count": 0, "min": null, "max": null, "sum": 0.0, "avg": null});
        }
        json!({
            "count": self.count,
            "min": self.min,
            "max": self.max,
            "sum": self.sum,
            "avg": self.sum / self.count as f64,
        })
    }
}

/// Per-segment aggregation maps, hashed with aHash rather than SipHash.
///
/// These are keyed by a term ordinal or a number and are written once per *value per
/// document*, which made hashing the single largest cost of a terms aggregation after
/// the sort key: SipHash is built to resist hash-flooding from untrusted keys, and
/// these keys come from the index's own dictionary, not from a caller. The fruit that
/// leaves the segment keeps the standard hasher, because it is built once.
type SegMap<K, V> = HashMap<K, V, ahash::RandomState>;
type SegSet<K> = HashSet<K, ahash::RandomState>;

/// One compiled aggregation. Field names are already resolved to fast slots.
enum AggSpec {
    /// `terms` with sub-aggregations under each bucket.
    ///
    /// Separate from [`AggSpec::Terms`] rather than an option on it, so the
    /// plain case keeps the whole-segment fast path untouched: that path
    /// counts terms straight off the column without visiting a document,
    /// and sub-aggregations need the documents.
    TermsNested {
        slot: usize,
        size: usize,
        children: AggsPlan,
    },
    Terms {
        slot: usize,
        size: usize,
        /// The inverted index this field's values are also written to, when
        /// there is one and its terms are the values themselves.
        ///
        /// A `terms` aggregation over every document is a list of how many
        /// documents hold each value, and for an indexed keyword field the term
        /// dictionary already knows: that is what a posting list's document
        /// frequency is. Reading it costs one pass over the distinct values
        /// rather than one over the documents, which is the difference between
        /// an aggregation that slows down as the corpus grows and one that does
        /// not. `None` when the field is not indexed, or is analysed, so its
        /// terms are tokens rather than whole values.
        dictionary: Option<tantivy::schema::Field>,
    },
    Range {
        slot: usize,
        ranges: Vec<RangeBucket>,
    },
    /// `range` with sub-aggregations. Separate for the reason
    /// [`AggSpec::TermsNested`] is.
    RangeNested {
        slot: usize,
        ranges: Vec<RangeBucket>,
        children: AggsPlan,
    },
    Cardinality {
        slot: usize,
        /// The inverted index whose distinct terms are this field's distinct
        /// values. See [`AggSpec::Terms::dictionary`].
        dictionary: Option<tantivy::schema::Field>,
    },
    ValueCount {
        slot: usize,
    },
    Stats {
        slot: usize,
    },
    /// `percentiles`, or `percentile_ranks` when `ranks`: one sketch, read
    /// one way or the other.
    Percentiles {
        slot: usize,
        points: Vec<f64>,
        ranks: bool,
    },
    /// The best `size` documents of the enclosing bucket.
    ///
    /// Holds a compiled sort rather than reading one from the request: the
    /// order is the one a search with no `sort` uses, so a bucket's documents
    /// come back in the same order the top-level hits would. An explicit sort
    /// is refused at parse time rather than compiled here.
    TopHits {
        size: usize,
        sort: Arc<CompiledSort>,
    },
    DateHistogram {
        slot: usize,
        cut: wagon_core::date::Buckets,
        min_doc_count: u64,
        /// The most live buckets one segment may hold before the search is
        /// failed. A histogram's bucket count comes from the spread of the
        /// data divided by the interval, so a one-second interval over a
        /// field holding years of timestamps is tens of millions of buckets
        /// from a request that looks small. Failing loudly beats answering
        /// after eating the machine.
        max_buckets: usize,
    },
    /// `date_histogram` with sub-aggregations. Separate for the reason
    /// [`AggSpec::TermsNested`] is.
    DateHistogramNested {
        slot: usize,
        cut: wagon_core::date::Buckets,
        min_doc_count: u64,
        max_buckets: usize,
        children: AggsPlan,
    },
    Filter {
        factory: Arc<dyn PredicateFactory>,
        children: AggsPlan,
    },
    /// `filters`: several named buckets, each its own predicate, sharing one
    /// sub-aggregation plan. A document is offered to every bucket, so one
    /// document can be counted in several -- they are independent filters,
    /// not a partition of the matches.
    Filters {
        buckets: Vec<(String, Arc<dyn PredicateFactory>)>,
        children: AggsPlan,
        anonymous: bool,
    },
}

/// Turns a `filter` aggregation's query into something that can say, per document,
/// whether it matches. `wagon-query` plugs in here for text queries.
pub type FilterCompiler<'a> =
    dyn Fn(&wagon_core::Query, &EvalEnv) -> Result<Arc<dyn PredicateFactory>> + 'a;

/// How a plan finds what it reads, which is nothing when it only merges.
struct Resolve<'a> {
    schema: &'a wagon_core::IndexSchema,
    slot: &'a dyn Fn(&str) -> Result<usize>,
    dictionary: &'a dyn Fn(&str) -> Option<tantivy::schema::Field>,
    filter: &'a dyn Fn(&wagon_core::Query) -> Result<Arc<dyn PredicateFactory>>,
}

/// The filter of a plan built by [`AggsPlan::for_merge`].
struct MergeOnly;

impl PredicateFactory for MergeOnly {
    fn for_segment(
        &self,
        _: &SegmentReader,
        _: &Arc<SegmentFastFields>,
    ) -> Result<Box<dyn DocPredicate>> {
        Err(WagonError::Internal(
            "a plan built to merge aggregations was asked to collect one".into(),
        ))
    }
}

/// A request's aggregations, compiled once and shared across segment threads.
pub struct AggsPlan {
    specs: Vec<(String, AggSpec)>,
}

impl AggsPlan {
    /// Compile the request's aggregation tree. `filter` sub-queries are compiled
    /// with [`FastFieldPredicate`]; use [`AggsPlan::compile_with`] to supply another
    /// predicate source (`wagon-query`, for text queries).
    ///
    /// Every field named is checked with `wagon_schema::require_fast`, so a request
    /// aggregating over a field nobody declared `fast` gets a 400 that says so
    /// rather than a silently empty bucket list.
    pub fn compile(aggs: &BTreeMap<String, Aggregation>, env: &EvalEnv) -> Result<Self> {
        Self::compile_with(aggs, env, &|q: &wagon_core::Query, env: &EvalEnv| {
            Ok(Arc::new(FastFieldPredicate::compile(q, env)?) as Arc<dyn PredicateFactory>)
        })
    }

    /// As [`AggsPlan::compile`], with `make_filter` turning a `filter` aggregation's
    /// query into a predicate factory.
    pub fn compile_with(
        aggs: &BTreeMap<String, Aggregation>,
        env: &EvalEnv,
        make_filter: &FilterCompiler,
    ) -> Result<Self> {
        Self::build(
            aggs,
            &Resolve {
                schema: &env.schema,
                slot: &|name| env.fast_slot(name),
                dictionary: &|name| term_dictionary_field(env, name),
                filter: &|q| make_filter(q, env),
            },
        )
    }

    /// The plan for merging and rendering fruits that were collected elsewhere.
    ///
    /// Rendering needs the shape of the request -- names, sizes, intervals --
    /// and no column, so a node coordinating a search can do it for an index
    /// none of whose shards it holds. Nothing can be collected with this plan:
    /// it has no column slots, and its filters refuse to open.
    pub fn for_merge(
        aggs: &BTreeMap<String, Aggregation>,
        schema: &wagon_core::IndexSchema,
    ) -> Result<Self> {
        Self::build(
            aggs,
            &Resolve {
                schema,
                slot: &|_| Ok(usize::MAX),
                dictionary: &|_| None,
                filter: &|_| Ok(Arc::new(MergeOnly) as Arc<dyn PredicateFactory>),
            },
        )
    }

    fn build(aggs: &BTreeMap<String, Aggregation>, with: &Resolve<'_>) -> Result<Self> {
        let mut specs = Vec::with_capacity(aggs.len());
        for (name, agg) in aggs {
            let spec = match agg {
                Aggregation::Terms { field, size, aggs } if aggs.is_empty() => AggSpec::Terms {
                    slot: (with.slot)(field)?,
                    size: *size,
                    dictionary: (with.dictionary)(field),
                },
                Aggregation::Terms { field, size, aggs } => {
                    let children = AggsPlan::build(aggs, with)?;
                    children.refuse_under_buckets(name, "terms")?;
                    AggSpec::TermsNested {
                        slot: (with.slot)(field)?,
                        size: *size,
                        children,
                    }
                }
                Aggregation::Range {
                    field,
                    ranges,
                    aggs,
                } if aggs.is_empty() => AggSpec::Range {
                    slot: (with.slot)(field)?,
                    ranges: ranges.clone(),
                },
                Aggregation::Range {
                    field,
                    ranges,
                    aggs,
                } => {
                    let children = AggsPlan::build(aggs, with)?;
                    children.refuse_under_buckets(name, "range")?;
                    AggSpec::RangeNested {
                        slot: (with.slot)(field)?,
                        ranges: ranges.clone(),
                        children,
                    }
                }
                Aggregation::Cardinality { field } => AggSpec::Cardinality {
                    slot: (with.slot)(field)?,
                    dictionary: (with.dictionary)(field),
                },
                Aggregation::ValueCount { field } => AggSpec::ValueCount {
                    slot: (with.slot)(field)?,
                },
                Aggregation::TopHits { size } => AggSpec::TopHits {
                    size: *size,
                    // The empty key list is what a search with no `sort`
                    // compiles to: score descending, document id breaking
                    // ties. Sharing the function rather than hand-rolling a
                    // score comparator here means a bucket's documents and
                    // the response's own hits can never drift apart.
                    sort: Arc::new(CompiledSort::compile(&[], with.schema)?),
                },
                Aggregation::DateHistogram {
                    field,
                    interval_ms,
                    calendar,
                    offset_ms,
                    min_doc_count,
                    aggs,
                } => {
                    let cut = wagon_core::date::Buckets {
                        interval_ms: *interval_ms,
                        calendar: *calendar,
                        offset_ms: *offset_ms,
                    };
                    cut.check()?;
                    let slot = (with.slot)(field)?;
                    let min_doc_count = *min_doc_count;
                    let max_buckets = wagon_core::limits::Limits::default().max_agg_buckets;
                    if aggs.is_empty() {
                        AggSpec::DateHistogram {
                            slot,
                            cut,
                            min_doc_count,
                            max_buckets,
                        }
                    } else {
                        let children = AggsPlan::build(aggs, with)?;
                        children.refuse_under_buckets(name, "date_histogram")?;
                        AggSpec::DateHistogramNested {
                            slot,
                            cut,
                            min_doc_count,
                            max_buckets,
                            children,
                        }
                    }
                }
                Aggregation::Percentiles { field, percents } => AggSpec::Percentiles {
                    slot: (with.slot)(field)?,
                    points: percents.clone(),
                    ranks: false,
                },
                Aggregation::PercentileRanks { field, values } => AggSpec::Percentiles {
                    slot: (with.slot)(field)?,
                    points: values.clone(),
                    ranks: true,
                },
                Aggregation::Stats { field } => AggSpec::Stats {
                    slot: (with.slot)(field)?,
                },
                Aggregation::Filter { query, aggs } => AggSpec::Filter {
                    factory: (with.filter)(query)?,
                    children: AggsPlan::build(aggs, with)?,
                },
                Aggregation::Filters {
                    buckets,
                    aggs,
                    anonymous,
                } => AggSpec::Filters {
                    buckets: buckets
                        .iter()
                        .map(|b| Ok((b.key.clone(), (with.filter)(&b.query)?)))
                        .collect::<Result<Vec<_>>>()?,
                    children: AggsPlan::build(aggs, with)?,
                    anonymous: *anonymous,
                },
            };
            specs.push((name.clone(), spec));
        }
        Ok(AggsPlan { specs })
    }

    pub fn is_empty(&self) -> bool {
        self.specs.is_empty()
    }

    /// Whether any aggregation here ranks documents, whatever the hits are
    /// sorted by.
    fn needs_score(&self) -> bool {
        self.specs.iter().any(|(_, spec)| match spec {
            AggSpec::TopHits { sort, .. } => sort.needs_score(),
            AggSpec::Filter { children, .. }
            | AggSpec::Filters { children, .. }
            | AggSpec::RangeNested { children, .. }
            | AggSpec::DateHistogramNested { children, .. }
            | AggSpec::TermsNested { children, .. } => children.needs_score(),
            _ => false,
        })
    }

    /// Refuse the sub-aggregations a bucket opened mid-collection cannot hold.
    ///
    /// Every aggregation here needs one accumulator per bucket, and buckets
    /// are discovered while reading documents, long after the segment reader
    /// has gone. All of them can be built from the fast fields alone -- bar
    /// `filter` and `filters`, whose predicates are compiled against the
    /// reader. Rather than keep a reader alive for the length of a
    /// collection, those two are refused by name, here, where the message can
    /// say which aggregation and why. A `range` knows its buckets up front and
    /// could hold them, but not once it is itself inside a `terms`, and a rule
    /// that depends on what is further out is harder to learn than this one.
    fn refuse_under_buckets(&self, parent: &str, parent_kind: &str) -> Result<()> {
        for (name, spec) in &self.specs {
            let kind = match spec {
                AggSpec::Filter { .. } => "filter",
                AggSpec::Filters { .. } => "filters",
                _ => continue,
            };
            return Err(WagonError::BadRequest(format!(
                "aggregation `{parent}` cannot hold `{name}`: a `{kind}` inside \
                 a `{parent_kind}` bucket is not supported. Invert it -- put the \
                 `{parent_kind}` inside the `{kind}` -- or ask for the `{kind}` \
                 alongside."
            )));
        }
        Ok(())
    }

    /// One bucket's accumulators. Buckets appear as documents are read, so
    /// this takes no reader: see [`AggsPlan::refuse_under_buckets`].
    fn fresh_bucket(&self, ff: &Arc<SegmentFastFields>) -> SegAggs {
        SegAggs {
            nodes: self
                .specs
                .iter()
                .map(|(_, spec)| match spec {
                    AggSpec::Terms { slot, .. } => SegAgg::Terms(terms_counter(ff, *slot)),
                    AggSpec::TermsNested { .. } => SegAgg::TermsNested {
                        ff: Arc::clone(ff),
                        buckets: HashMap::new(),
                        overflow: false,
                    },
                    AggSpec::Range { ranges, .. } => SegAgg::Range(vec![0; ranges.len()]),
                    AggSpec::RangeNested {
                        ranges, children, ..
                    } => children.fresh_ranges(ranges.len(), ff),
                    AggSpec::DateHistogramNested { .. } => SegAgg::DateHistogramNested {
                        ff: Arc::clone(ff),
                        buckets: HashMap::new(),
                        overflow: false,
                    },
                    AggSpec::Cardinality { .. } => SegAgg::Cardinality(SegSet::default()),
                    AggSpec::ValueCount { .. } => SegAgg::ValueCount(0),
                    AggSpec::DateHistogram { .. } => SegAgg::DateHistogram(HashMap::new()),
                    AggSpec::Percentiles { .. } => {
                        SegAgg::Percentiles(crate::sketch::Percentiles::default())
                    }
                    AggSpec::Stats { .. } => SegAgg::Stats(StatsAcc::default()),
                    AggSpec::TopHits { size, sort } => {
                        SegAgg::TopHits(BoundedTop::new(Arc::clone(sort), *size), 0)
                    }
                    // Refused at compile time by `refuse_under_buckets`.
                    AggSpec::Filter { .. } | AggSpec::Filters { .. } => SegAgg::ValueCount(0),
                })
                .collect(),
        }
    }

    /// A `range`'s buckets, which are all known before a document is read.
    fn fresh_ranges(&self, n: usize, ff: &Arc<SegmentFastFields>) -> SegAgg {
        SegAgg::RangeNested((0..n).map(|_| (0, self.fresh_bucket(ff))).collect())
    }

    fn for_segment(&self, reader: &SegmentReader, ff: &Arc<SegmentFastFields>) -> Result<SegAggs> {
        let mut nodes = Vec::with_capacity(self.specs.len());
        for (_, spec) in &self.specs {
            nodes.push(match spec {
                AggSpec::Terms { slot, .. } => SegAgg::Terms(terms_counter(ff, *slot)),
                AggSpec::TermsNested { .. } => SegAgg::TermsNested {
                    ff: Arc::clone(ff),
                    buckets: HashMap::new(),
                    overflow: false,
                },
                AggSpec::Range { ranges, .. } => SegAgg::Range(vec![0; ranges.len()]),
                AggSpec::RangeNested {
                    ranges, children, ..
                } => children.fresh_ranges(ranges.len(), ff),
                AggSpec::DateHistogramNested { .. } => SegAgg::DateHistogramNested {
                    ff: Arc::clone(ff),
                    buckets: HashMap::new(),
                    overflow: false,
                },
                AggSpec::Cardinality { .. } => SegAgg::Cardinality(SegSet::default()),
                AggSpec::ValueCount { .. } => SegAgg::ValueCount(0),
                AggSpec::DateHistogram { .. } => SegAgg::DateHistogram(HashMap::new()),
                AggSpec::Percentiles { .. } => {
                    SegAgg::Percentiles(crate::sketch::Percentiles::default())
                }
                AggSpec::Stats { .. } => SegAgg::Stats(StatsAcc::default()),
                AggSpec::TopHits { size, sort } => {
                    SegAgg::TopHits(BoundedTop::new(Arc::clone(sort), *size), 0)
                }
                AggSpec::Filter { factory, children } => SegAgg::Filter {
                    pred: factory.for_segment(reader, ff)?,
                    doc_count: 0,
                    children: Box::new(children.for_segment(reader, ff)?),
                },
                AggSpec::Filters {
                    buckets, children, ..
                } => {
                    let mut nodes = Vec::with_capacity(buckets.len());
                    for (_, factory) in buckets {
                        nodes.push((
                            factory.for_segment(reader, ff)?,
                            0u64,
                            Box::new(children.for_segment(reader, ff)?),
                        ));
                    }
                    SegAgg::Filters(nodes)
                }
            });
        }
        Ok(SegAggs { nodes })
    }

    /// Whether this plan can count a whole segment without walking it.
    ///
    /// An aggregation that counts *values* can: `stats` and `value_count` each
    /// read a column and fold every value in, so the values can be taken in
    /// column order and nothing cares which document each came from. A `range`
    /// counts documents, and can only while no document holds two values;
    /// [`AggsPlan::scan_all`] checks the column for that.
    ///
    /// A `terms` aggregation cannot, and this is worth being precise about. Its
    /// `doc_count` counts *documents*, so a document holding the same value
    /// twice must only count once — and a row in column order does not say
    /// which document it belongs to, so a scan has no way to tell a repeat
    /// within one document from the same value in the next. `terms` over
    /// everything is answered a better way instead: see
    /// [`AggsPlan::count_from_term_dictionary`].
    ///
    /// Anything else either needs the document itself (a filter's predicate, a
    /// script's position) or reads a column this cannot walk, and its presence
    /// sends the whole segment down the per-document path rather than splitting
    /// the work in two and reading the columns twice.
    fn scannable(&self) -> bool {
        !self.specs.is_empty()
            && self.specs.iter().all(|(_, spec)| {
                matches!(
                    spec,
                    AggSpec::Range { .. } | AggSpec::Stats { .. } | AggSpec::ValueCount { .. }
                )
            })
    }

    /// Answer a `terms` aggregation from the inverted index instead of the documents.
    ///
    /// A `terms` aggregation over every document asks, for each value, how many
    /// documents hold it. For an indexed keyword field a posting list already
    /// records exactly that, as its document frequency, so the answer is a pass
    /// over the distinct values rather than a pass over the corpus. That is the
    /// difference between an aggregation that slows down as the index grows and
    /// one that does not, and at ten million documents it is the difference
    /// between hundreds of milliseconds and single-figure ones.
    ///
    /// It also counts documents rather than values, which is what `doc_count`
    /// has always meant: a document holding the same value twice falls in that
    /// bucket once. The per-document path skips repeats to agree.
    ///
    /// **The caller must have established that every document counts.** A
    /// document frequency is over the whole segment and cannot be narrowed, so
    /// a filtered query cannot use this. Deletes rule it out too: a deleted
    /// document is still in the posting list, and its frequency still counts it.
    fn count_from_term_dictionary(&self, state: &mut SegAggs, reader: &SegmentReader) -> bool {
        let eligible = state
            .nodes
            .iter()
            .zip(self.specs.iter())
            .all(|(node, (_, spec))| {
                matches!(
                    (node, spec),
                    (
                        SegAgg::Terms(_),
                        AggSpec::Terms {
                            dictionary: Some(_),
                            ..
                        }
                    ) | (
                        SegAgg::Cardinality(_),
                        AggSpec::Cardinality {
                            dictionary: Some(_),
                            ..
                        }
                    )
                )
            });
        if !eligible {
            return false;
        }

        // Read every dictionary before writing any counts. A failure halfway
        // would leave some aggregations answered and the rest empty, and the
        // caller's fallback would then count the answered ones a second time.
        let mut counted: Vec<TermCounts> = Vec::with_capacity(self.specs.len());
        for (_, spec) in self.specs.iter() {
            let (AggSpec::Terms {
                dictionary: Some(field),
                ..
            }
            | AggSpec::Cardinality {
                dictionary: Some(field),
                ..
            }) = spec
            else {
                return false;
            };
            let Ok(inverted) = reader.inverted_index(*field) else {
                return false;
            };
            let mut by_key: SegMap<SegKey, u64> = SegMap::default();
            let Ok(mut terms) = inverted.terms().stream() else {
                return false;
            };
            while terms.advance() {
                let doc_freq = terms.value().doc_freq as u64;
                if doc_freq == 0 {
                    continue;
                }
                let Ok(term) = std::str::from_utf8(terms.key()) else {
                    // A keyword field holds whatever string was indexed, and
                    // the walk would have read it back through the same
                    // dictionary. Anything that is not text is not a value this
                    // can group by, so give up rather than invent a key.
                    return false;
                };
                by_key.insert(
                    SegKey::Value(fields::AggKey::Str(term.to_string())),
                    doc_freq,
                );
            }
            counted.push(TermCounts::Keys(by_key));
        }

        for (node, counts) in state.nodes.iter_mut().zip(counted) {
            match node {
                SegAgg::Terms(slot) => *slot = counts,
                // `cardinality` is how many distinct values there are, and the
                // dictionary is the list of them. The keys go in rather than a
                // number, because two segments holding the same value must not
                // count it twice and only the keys can say so.
                SegAgg::Cardinality(seen) => {
                    if let TermCounts::Keys(by_key) = counts {
                        seen.extend(by_key.into_keys());
                    } else {
                        unreachable!("the dictionary pass always builds keys")
                    }
                }
                _ => unreachable!("checked above"),
            }
        }
        true
    }

    /// Count every document of a segment straight from the columns.
    ///
    /// The per-document path asks the column index where each document's values
    /// start, which for an optional or multi-valued column is a rank query once
    /// per document and, over a whole segment, the bulk of a terms aggregation's
    /// time. When the whole segment is wanted, those row ranges are one
    /// contiguous run, and the counting is a walk over the values with no index
    /// lookup in it at all.
    ///
    /// **The caller must have established that every document in `0..max_doc` is
    /// wanted** -- the query matches everything, and the segment has no deletes.
    /// A row does not say which document it belongs to, so a caller that wanted
    /// a subset would count rows it meant to skip. Returns `false` having counted
    /// nothing if any slot is not a string column, leaving the caller to walk.
    fn scan_all(&self, state: &mut SegAggs, max_doc: u32, ff: &SegmentFastFields) -> bool {
        // Decide before counting anything. Giving up halfway would leave the
        // nodes already scanned holding counts, and the caller's fallback would
        // then walk the same documents again and count them twice -- a wrong
        // answer rather than a slow one.
        let eligible = state
            .nodes
            .iter()
            .zip(self.specs.iter())
            .all(|(node, (_, spec))| match (node, spec) {
                (SegAgg::Range(_), AggSpec::Range { slot, .. }) => {
                    // A document with two values in one range counts once,
                    // and a row does not say whose it is.
                    fields::has_num_column(ff, *slot) && !fields::is_multi_valued(ff, *slot)
                }
                (SegAgg::Stats(_), AggSpec::Stats { slot }) => fields::has_num_column(ff, *slot),
                // Unlike `date_histogram`, a percentile is over values and not
                // over documents: a document holding three values contributes
                // three, exactly as `stats` does. So this path is safe here.
                (SegAgg::Percentiles(_), AggSpec::Percentiles { slot, .. }) => {
                    fields::has_num_column(ff, *slot)
                }
                (SegAgg::ValueCount(_), AggSpec::ValueCount { slot }) => {
                    fields::has_any_column(ff, *slot)
                }
                // `date_histogram` is deliberately not eligible. This path walks
                // values over a row range without document boundaries, which is
                // what makes it fast and is exactly what a histogram cannot use:
                // a document holding two timestamps in the same bucket has to
                // count once, and telling that from two documents needs the
                // boundary this walk does not have. It falls back to the
                // per-document path and is correct there.
                _ => false,
            });
        if !eligible {
            return false;
        }
        let docs = 0..max_doc;
        for (node, (_, spec)) in state.nodes.iter_mut().zip(self.specs.iter()) {
            match (node, spec) {
                (SegAgg::Range(counts), AggSpec::Range { slot, ranges }) => {
                    fields::for_each_num_in_range(ff, *slot, docs.clone(), &mut |v| {
                        for (i, r) in ranges.iter().enumerate() {
                            if in_range(r, v) {
                                counts[i] += 1;
                            }
                        }
                    });
                }
                (SegAgg::Percentiles(p), AggSpec::Percentiles { slot, .. }) => {
                    fields::for_each_num_in_range(ff, *slot, docs.clone(), &mut |v| p.push(v));
                }
                (SegAgg::Stats(acc), AggSpec::Stats { slot }) => {
                    fields::for_each_num_in_range(ff, *slot, docs.clone(), &mut |v| acc.push(v));
                }
                (SegAgg::ValueCount(n), AggSpec::ValueCount { slot }) => {
                    // The number of values is the length of the row range: two
                    // ranks and a subtraction, with nothing walked at all.
                    *n += fields::count_values_in_range(ff, *slot, docs.clone()).unwrap_or(0);
                }
                _ => unreachable!("checked above"),
            }
        }
        true
    }

    fn collect(&self, state: &mut SegAggs, doc: u32, ff: &SegmentFastFields, eval: &SegmentEval) {
        for (node, (_, spec)) in state.nodes.iter_mut().zip(self.specs.iter()) {
            match (node, spec) {
                (SegAgg::Terms(counts), AggSpec::Terms { slot, .. }) => match counts {
                    // Counting by ordinal is the hot path, so it does not build a
                    // `SegKey` per value only to match it apart again.
                    TermCounts::Ords(by_ord) => {
                        // `doc_count` is a count of documents. A document that
                        // holds the same value twice belongs to that bucket
                        // once, so a repeat is skipped.
                        let mut seen = OncePerDoc::default();
                        fields::for_each_ord(ff, *slot, doc, &mut |ord| {
                            if !seen.is_new(&ord) {
                                return;
                            }
                            if let Some(c) = by_ord.get_mut(ord as usize) {
                                *c += 1;
                            }
                        });
                    }
                    TermCounts::Keys(by_key) => {
                        // As above: one document, one count per distinct value.
                        let mut seen = OncePerDoc::default();
                        fields::for_each_seg_key(ff, *slot, doc, &mut |k| {
                            if seen.is_new(&k) {
                                *by_key.entry(k).or_insert(0) += 1;
                            }
                        });
                    }
                },
                (SegAgg::Range(counts), AggSpec::Range { slot, ranges }) => {
                    let mut seen = OncePerDoc::default();
                    fields::for_each_num(ff, *slot, doc, |v| {
                        for (i, r) in ranges.iter().enumerate() {
                            if in_range(r, v) && seen.is_new(&i) {
                                counts[i] += 1;
                            }
                        }
                    });
                }
                (
                    SegAgg::RangeNested(buckets),
                    AggSpec::RangeNested {
                        slot,
                        ranges,
                        children,
                    },
                ) => {
                    let mut seen = OncePerDoc::default();
                    fields::for_each_num(ff, *slot, doc, |v| {
                        for (i, r) in ranges.iter().enumerate() {
                            if in_range(r, v) && seen.is_new(&i) {
                                let (count, state) = &mut buckets[i];
                                *count += 1;
                                children.collect(state, doc, ff, eval);
                            }
                        }
                    });
                }
                (SegAgg::Cardinality(seen), AggSpec::Cardinality { slot, .. }) => {
                    fields::for_each_seg_key(ff, *slot, doc, &mut |k| {
                        seen.insert(k);
                    });
                }
                (SegAgg::TopHits(top, seen), AggSpec::TopHits { .. }) => {
                    *seen += 1;
                    // The sort key is the same empty list the plan compiled,
                    // so there is nothing to read off a column: the order is
                    // score descending with the document id breaking ties,
                    // and `BoundedTop` already does both. `doc_id_ord` is
                    // deferred behind the closure because resolving an id is
                    // an sstable lookup and only an admitted document needs
                    // one.
                    // One value, not none: `CompiledSort::compile(&[])`
                    // returns a single score spec, so the key this is
                    // compared against has length one. Offering an empty
                    // slice would compare nothing and admit everything.
                    let key = [crate::sort::SortValue::Num(eval.score() as f64)];
                    top.offer_ref_with(&key, eval.score(), 0, doc, || eval.doc_id_ord(doc));
                }
                (SegAgg::ValueCount(n), AggSpec::ValueCount { slot }) => {
                    *n += fields::count_values(ff, *slot, doc);
                }
                (SegAgg::DateHistogram(h), AggSpec::DateHistogram { slot, cut, .. }) => {
                    // One document counts once in a bucket even when it holds
                    // several values that floor to the same one, matching how
                    // `terms` counts documents rather than values.
                    let mut seen = OncePerDoc::default();
                    fields::for_each_num(ff, *slot, doc, |v| {
                        let bucket = cut.start(v.floor() as i64);
                        if seen.is_new(&bucket) {
                            *h.entry(bucket).or_insert(0) += 1;
                        }
                    });
                }
                (
                    SegAgg::DateHistogramNested {
                        ff: own_ff,
                        buckets,
                        overflow,
                    },
                    AggSpec::DateHistogramNested {
                        slot,
                        cut,
                        children,
                        ..
                    },
                ) => {
                    let mut seen = OncePerDoc::default();
                    fields::for_each_num(ff, *slot, doc, |v| {
                        let key = cut.start(v.floor() as i64);
                        if !seen.is_new(&key) {
                            return;
                        }
                        match open_bucket(buckets, key, children, own_ff) {
                            Some((count, state)) => {
                                *count += 1;
                                children.collect(state, doc, ff, eval);
                            }
                            None => *overflow = true,
                        }
                    });
                }
                (SegAgg::Percentiles(p), AggSpec::Percentiles { slot, .. }) => {
                    fields::for_each_num(ff, *slot, doc, |v| p.push(v));
                }
                (SegAgg::Stats(acc), AggSpec::Stats { slot }) => {
                    fields::for_each_num(ff, *slot, doc, |v| acc.push(v));
                }
                (
                    SegAgg::Filter {
                        pred,
                        doc_count,
                        children,
                    },
                    AggSpec::Filter {
                        children: child_plan,
                        ..
                    },
                ) => {
                    if !pred.matches(doc, eval) {
                        continue;
                    }
                    *doc_count += 1;
                    child_plan.collect(children, doc, ff, eval);
                }
                (
                    SegAgg::Filters(nodes),
                    AggSpec::Filters {
                        children: child_plan,
                        ..
                    },
                ) => {
                    // Every bucket sees every document: a `filters`
                    // aggregation is a list of independent questions, so one
                    // document can answer yes to several.
                    for (pred, doc_count, children) in nodes.iter_mut() {
                        if !pred.matches(doc, eval) {
                            continue;
                        }
                        *doc_count += 1;
                        child_plan.collect(children, doc, ff, eval);
                    }
                }
                (
                    SegAgg::TermsNested {
                        ff: own_ff,
                        buckets,
                        overflow,
                    },
                    AggSpec::TermsNested { slot, children, .. },
                ) => {
                    // One count per distinct value, as the plain `terms`
                    // path does it: a document holding the same value twice
                    // belongs to that bucket once.
                    let mut seen = OncePerDoc::default();
                    fields::for_each_seg_key(ff, *slot, doc, &mut |key| {
                        if !seen.is_new(&key) {
                            return;
                        }
                        match open_bucket(buckets, key, children, own_ff) {
                            Some((count, state)) => {
                                *count += 1;
                                children.collect(state, doc, ff, eval);
                            }
                            None => *overflow = true,
                        }
                    });
                }
                // Unreachable: state is built from this very plan.
                _ => {}
            }
        }
    }

    /// Merge every segment's fruit into the `aggs` map of a `SearchResponse`.
    pub fn merge(&self, fruits: Vec<AggFruits>) -> Result<BTreeMap<String, serde_json::Value>> {
        self.render(self.combine(fruits))
    }

    /// Merge fruits into one, without rendering it: what a node sends to the
    /// one coordinating a search.
    pub fn combine(&self, fruits: Vec<AggFruits>) -> AggFruits {
        let mut merged: Vec<Option<AggFruit>> = vec![None; self.specs.len()];
        for fruit in fruits {
            for (slot, value) in merged.iter_mut().zip(fruit.0) {
                match slot {
                    None => *slot = Some(value),
                    Some(acc) => acc.merge(value),
                }
            }
        }
        let mut out = AggFruits(
            self.specs
                .iter()
                .zip(merged)
                .map(|((_, spec), fruit)| fruit.unwrap_or_else(|| spec.empty_fruit()))
                .collect(),
        );
        self.trim(&mut out);
        out
    }

    /// Drop the `top_hits` documents past each aggregation's `size`. Merging
    /// cannot: the size is on the plan and not in the fruit.
    fn trim(&self, fruits: &mut AggFruits) {
        for ((_, spec), fruit) in self.specs.iter().zip(&mut fruits.0) {
            match (spec, fruit) {
                (AggSpec::TopHits { size, .. }, AggFruit::TopHits { hits, .. }) => {
                    hits.truncate(*size);
                }
                (AggSpec::Filter { children, .. }, AggFruit::Filter { children: f, .. }) => {
                    children.trim(f);
                }
                (
                    AggSpec::Filters { children, .. } | AggSpec::RangeNested { children, .. },
                    AggFruit::Filters(buckets),
                ) => {
                    for (_, f) in buckets {
                        children.trim(f);
                    }
                }
                (AggSpec::TermsNested { children, .. }, AggFruit::TermsNested { buckets, .. }) => {
                    for (_, f) in buckets.values_mut() {
                        children.trim(f);
                    }
                }
                (
                    AggSpec::DateHistogramNested { children, .. },
                    AggFruit::DateHistogramNested { buckets, .. },
                ) => {
                    for (_, f) in buckets.values_mut() {
                        children.trim(f);
                    }
                }
                _ => {}
            }
        }
    }

    /// Add these aggregations, computed from `fruits`, to a rendered bucket.
    /// No fruits is a bucket no document fell in, and its aggregations still
    /// answer: a chart reads the same keys from every bucket.
    fn render_into(
        &self,
        mut bucket: serde_json::Value,
        fruits: Vec<AggFruits>,
    ) -> Result<serde_json::Value> {
        for (name, value) in self.merge(fruits)? {
            bucket[name] = value;
        }
        Ok(bucket)
    }

    fn render(&self, fruits: AggFruits) -> Result<BTreeMap<String, serde_json::Value>> {
        let mut out = BTreeMap::new();
        for ((name, spec), fruit) in self.specs.iter().zip(fruits.0) {
            out.insert(name.clone(), spec.render(fruit)?);
        }
        Ok(out)
    }
}

/// Which buckets one document has already been counted in.
///
/// A column holds a document's values in the order they were written, repeats
/// included, so the same bucket can come up again with another in between. A
/// document with a single value, which is nearly all of them, costs no
/// allocation here.
struct OncePerDoc<T> {
    last: Option<T>,
    earlier: Vec<T>,
}

impl<T> Default for OncePerDoc<T> {
    fn default() -> Self {
        OncePerDoc {
            last: None,
            earlier: Vec::new(),
        }
    }
}

impl<T: Clone + PartialEq> OncePerDoc<T> {
    #[inline]
    fn is_new(&mut self, v: &T) -> bool {
        if self.last.as_ref() == Some(v) || self.earlier.contains(v) {
            return false;
        }
        self.earlier.extend(self.last.replace(v.clone()));
        true
    }
}

/// Half-open `[from, to)`: a value on a boundary belongs to exactly one of two
/// adjacent buckets, never both.
#[inline]
fn in_range(r: &RangeBucket, v: f64) -> bool {
    r.from.is_none_or(|from| v >= from) && r.to.is_none_or(|to| v < to)
}

/// The bucket for `key`, opened if this is its first document. `None` once
/// there are [`MAX_NESTED_BUCKETS`] and this would be another.
fn open_bucket<'a, K: std::hash::Hash + Eq>(
    buckets: &'a mut HashMap<K, (u64, SegAggs)>,
    key: K,
    children: &AggsPlan,
    ff: &Arc<SegmentFastFields>,
) -> Option<&'a mut (u64, SegAggs)> {
    let full = buckets.len() >= MAX_NESTED_BUCKETS;
    match buckets.entry(key) {
        Entry::Occupied(e) => Some(e.into_mut()),
        Entry::Vacant(_) if full => None,
        Entry::Vacant(e) => Some(e.insert((0, children.fresh_bucket(ff)))),
    }
}

/// The answer of a `terms`, with how many documents are in the buckets that
/// `size` cut off where there are any.
pub fn terms_answer(buckets: Vec<serde_json::Value>, other: u64) -> serde_json::Value {
    let mut out = json!({ "buckets": buckets });
    if other > 0 {
        out["sum_other_doc_count"] = json!(other);
    }
    out
}

/// The buckets a histogram answers with, in order: those holding at least
/// `min_doc_count` documents, or every one between the first and the last when
/// that is zero.
fn histogram_keys(
    cut: &wagon_core::date::Buckets,
    min_doc_count: u64,
    max_buckets: usize,
    counted: impl Iterator<Item = (i64, u64)>,
) -> Result<Vec<i64>> {
    let mut keys: Vec<i64> = counted
        .filter(|(_, n)| *n >= min_doc_count)
        .map(|(k, _)| k)
        .collect();
    keys.sort_unstable();
    let (Some(&first), Some(&last)) = (keys.first(), keys.last()) else {
        return Ok(keys);
    };
    if min_doc_count > 0 {
        return Ok(keys);
    }
    // Fill the gaps. A chart that silently omits an empty Tuesday draws a line
    // from Monday to Wednesday, which reads as "nothing happened" rather than
    // "nothing was recorded" -- the two look identical and mean opposite things
    // during an outage.
    //
    // The span is finite because it runs between observed keys, never to now
    // and never to a bound in the request, so an index holding one old document
    // and one new one is the worst case and it is capped here.
    let n = cut.at_most_between(first, last);
    if n > max_buckets {
        // Fail the search rather than answer with fewer buckets than were asked
        // for. A truncated histogram is a chart that is wrong without looking
        // wrong, and the client has no way to tell from the response that the
        // tail is missing.
        return Err(wagon_core::WagonError::TooCostly(format!(
            "date_histogram would fill {n} buckets between {first} and {last}, over the \
             limit of {max_buckets}. Widen the interval, or set min_doc_count to 1 to \
             return only the buckets that hold something"
        )));
    }
    Ok(cut.between(first, last).collect())
}

/// Refuse to answer from buckets that stopped being opened part way.
fn refuse_overflow(kind: &str, overflow: bool, instead: &str) -> Result<()> {
    if !overflow {
        return Ok(());
    }
    Err(WagonError::BadRequest(format!(
        "a `{kind}` aggregation with sub-aggregations opened more than \
         {MAX_NESTED_BUCKETS} buckets. Each bucket carries its own accumulators, \
         so {instead}."
    )))
}

/// Fill in each candidate's document id from its segment-local ordinal.
///
/// Mirrors what `top_hits::resolve_page` does for the response's own hits,
/// and deliberately so: a bucket's documents and the top-level hits should
/// not be able to disagree about what a document's id is.
fn resolve_candidate_ids(hits: &mut [Candidate], eval: &SegmentEval) {
    if hits.is_empty() {
        return;
    }
    let mut batch: Vec<(u64, usize)> = hits
        .iter()
        .enumerate()
        .filter_map(|(i, c)| c.id_ord.map(|ord| (ord, i)))
        .collect();
    let mut text: Vec<String> = vec![String::new(); hits.len()];
    let batched = !batch.is_empty() && eval.resolve_doc_ids(&mut batch, &mut text);
    for (i, c) in hits.iter_mut().enumerate() {
        c.id = if batched {
            std::mem::take(&mut text[i])
        } else {
            eval.doc_id(c.doc)
        };
    }
}

impl AggSpec {
    fn empty_fruit(&self) -> AggFruit {
        match self {
            AggSpec::Terms { .. } => AggFruit::Terms(HashMap::new()),
            AggSpec::TermsNested { .. } => AggFruit::TermsNested {
                buckets: HashMap::new(),
                overflow: false,
            },
            AggSpec::TopHits { .. } => AggFruit::TopHits {
                hits: Vec::new(),
                total: 0,
            },
            AggSpec::DateHistogram { .. } => AggFruit::DateHistogram(HashMap::new()),
            AggSpec::Percentiles { .. } => {
                AggFruit::Percentiles(crate::sketch::Percentiles::default())
            }
            AggSpec::Range { ranges, .. } => AggFruit::Range(vec![0; ranges.len()]),
            AggSpec::Cardinality { .. } => AggFruit::Cardinality(HashSet::new()),
            AggSpec::ValueCount { .. } => AggFruit::ValueCount(0),
            AggSpec::Stats { .. } => AggFruit::Stats(StatsAcc::default()),
            AggSpec::Filter { children, .. } => AggFruit::Filter {
                doc_count: 0,
                children: children.combine(Vec::new()),
            },
            AggSpec::Filters {
                buckets, children, ..
            } => AggFruit::Filters(
                buckets
                    .iter()
                    .map(|_| (0, children.combine(Vec::new())))
                    .collect(),
            ),
            AggSpec::RangeNested {
                ranges, children, ..
            } => AggFruit::Filters(
                ranges
                    .iter()
                    .map(|_| (0, children.combine(Vec::new())))
                    .collect(),
            ),
            AggSpec::DateHistogramNested { .. } => AggFruit::DateHistogramNested {
                buckets: HashMap::new(),
                overflow: false,
            },
        }
    }

    fn render(&self, fruit: AggFruit) -> Result<serde_json::Value> {
        Ok(match (self, fruit) {
            (AggSpec::TopHits { .. }, AggFruit::TopHits { hits, total }) => {
                let max_score = hits.first().map(|h| h.score);
                // `_source` is there only when the fruit crossed a shard,
                // because only the shard could have read it. This renderer
                // has no document store -- by design, it runs where only
                // columns are in scope -- so on a single shard the engine
                // fills bodies afterwards by walking for `hits.hits` nodes. A
                // reader seeing `_id` and `_score` and no `_source` is
                // looking at a renderer that did its job and an engine that
                // did not.
                json!({
                    "hits": {
                        "total": {"value": total, "relation": "eq"},
                        "max_score": max_score,
                        "hits": hits.iter().map(|h| {
                            let mut hit = json!({"_id": h.id, "_score": h.score});
                            if let Some(source) = &h.source {
                                hit["_source"] = source.clone();
                            }
                            hit
                        }).collect::<Vec<_>>(),
                    }
                })
            }
            (
                AggSpec::TermsNested { size, children, .. },
                AggFruit::TermsNested { buckets, overflow },
            ) => {
                refuse_overflow(
                    "terms",
                    overflow,
                    "a high-cardinality field costs memory per distinct value. Narrow \
                     the query, or aggregate on a field with fewer values",
                )?;
                let mut ordered: Vec<(AggKey, (u64, AggFruits))> = buckets.into_iter().collect();
                // Count descending, key ascending, exactly as the plain
                // `terms` path orders it: two runs over the same data must
                // agree on which of several equally common terms made the cut.
                ordered.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then_with(|| a.0.cmp(&b.0)));
                let other: u64 = ordered.iter().skip(*size).map(|(_, (n, _))| n).sum();
                ordered.truncate(*size);
                let mut rendered = Vec::with_capacity(ordered.len());
                for (key, (count, fruits)) in ordered {
                    let bucket = json!({"key": key.to_json(), "doc_count": count});
                    rendered.push(children.render_into(bucket, vec![fruits])?);
                }
                terms_answer(rendered, other)
            }
            (AggSpec::Terms { size, .. }, AggFruit::Terms(counts)) => {
                let mut buckets: Vec<(AggKey, u64)> = counts.into_iter().collect();
                // Count descending, then the key ascending: the tie-break is on the
                // key so two runs over the same data agree on which of several
                // equally common terms made the cut.
                buckets.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                let other = buckets.iter().skip(*size).map(|(_, n)| n).sum();
                buckets.truncate(*size);
                let rendered = buckets
                    .into_iter()
                    .map(|(k, n)| json!({"key": k.to_json(), "doc_count": n}))
                    .collect();
                terms_answer(rendered, other)
            }
            (
                AggSpec::DateHistogram {
                    cut,
                    min_doc_count,
                    max_buckets,
                    ..
                },
                AggFruit::DateHistogram(counts),
            ) => {
                let counted = counts.iter().map(|(k, n)| (*k, *n));
                let buckets: Vec<_> = histogram_keys(cut, *min_doc_count, *max_buckets, counted)?
                    .into_iter()
                    .map(|k| json!({"key": k, "doc_count": counts.get(&k).unwrap_or(&0)}))
                    .collect();
                json!({ "buckets": buckets })
            }
            (
                AggSpec::DateHistogramNested {
                    cut,
                    min_doc_count,
                    max_buckets,
                    children,
                    ..
                },
                AggFruit::DateHistogramNested {
                    mut buckets,
                    overflow,
                },
            ) => {
                refuse_overflow(
                    "date_histogram",
                    overflow,
                    "a narrow interval over a long span costs memory per bucket. Widen \
                     the interval, or narrow the query",
                )?;
                let counted = buckets.iter().map(|(k, (n, _))| (*k, *n));
                let rendered = histogram_keys(cut, *min_doc_count, *max_buckets, counted)?
                    .into_iter()
                    .map(|k| {
                        let (n, fruits) = buckets.remove(&k).unzip();
                        let bucket = json!({"key": k, "doc_count": n.unwrap_or(0)});
                        children.render_into(bucket, fruits.into_iter().collect())
                    })
                    .collect::<Result<Vec<_>>>()?;
                json!({ "buckets": rendered })
            }
            (AggSpec::Range { ranges, .. }, AggFruit::Range(counts)) => json!({
                "buckets": ranges
                    .iter()
                    .zip(counts)
                    .map(|(r, n)| range_bucket(r, n))
                    .collect::<Vec<_>>()
            }),
            (
                AggSpec::RangeNested {
                    ranges, children, ..
                },
                AggFruit::Filters(per_bucket),
            ) => json!({
                "buckets": ranges
                    .iter()
                    .zip(per_bucket)
                    .map(|(r, (n, fruits))| {
                        children.render_into(range_bucket(r, n), vec![fruits])
                    })
                    .collect::<Result<Vec<_>>>()?
            }),
            (AggSpec::Cardinality { .. }, AggFruit::Cardinality(seen)) => {
                json!({ "value": seen.len() })
            }
            (AggSpec::ValueCount { .. }, AggFruit::ValueCount(n)) => json!({ "value": n }),
            (AggSpec::Stats { .. }, AggFruit::Stats(acc)) => acc.to_json(),
            (AggSpec::Percentiles { points, ranks, .. }, AggFruit::Percentiles(sketch)) => {
                crate::sketch::Percentiles::keyed(points, |p| match ranks {
                    true => sketch.rank(p),
                    false => sketch.percentile(p),
                })
            }
            (
                AggSpec::Filter { children, .. },
                AggFruit::Filter {
                    doc_count,
                    children: child_fruits,
                },
            ) => {
                let mut obj = serde_json::Map::new();
                obj.insert("doc_count".into(), json!(doc_count));
                for (name, value) in children.merge(vec![child_fruits])? {
                    obj.insert(name, value);
                }
                serde_json::Value::Object(obj)
            }
            (
                AggSpec::Filters {
                    buckets,
                    children,
                    anonymous,
                },
                AggFruit::Filters(per_bucket),
            ) => {
                let one = |(count, fruits): &(u64, AggFruits)| -> Result<serde_json::Value> {
                    let mut obj = serde_json::Map::new();
                    obj.insert("doc_count".into(), json!(count));
                    for (name, value) in children.merge(vec![fruits.clone()])? {
                        obj.insert(name, value);
                    }
                    Ok(serde_json::Value::Object(obj))
                };
                // The anonymous form is answered as a list, in the order the
                // filters were given, because that position is the only name
                // the client has for them.
                if *anonymous {
                    let rendered: Result<Vec<_>> = per_bucket.iter().map(one).collect();
                    json!({ "buckets": rendered? })
                } else {
                    let mut map = serde_json::Map::new();
                    for ((key, _), fruit) in buckets.iter().zip(per_bucket.iter()) {
                        map.insert(key.clone(), one(fruit)?);
                    }
                    json!({ "buckets": serde_json::Value::Object(map) })
                }
            }
            // Unreachable: fruits are built from this very plan.
            _ => serde_json::Value::Null,
        })
    }
}

fn range_bucket(r: &RangeBucket, doc_count: u64) -> serde_json::Value {
    json!({
        "key": r.key.clone().unwrap_or_else(|| range_key(r)),
        "from": r.from,
        "to": r.to,
        "doc_count": doc_count,
    })
}

fn range_key(r: &RangeBucket) -> String {
    let side = |v: Option<f64>| match v {
        Some(v) => format!("{v}"),
        None => "*".to_string(),
    };
    format!("{}-{}", side(r.from), side(r.to))
}

/// One document a `top_hits` aggregation kept.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TopHit {
    pub id: String,
    pub score: f32,
    /// Filled by the shard that holds the document, when the fruit is about to
    /// leave it. An id is only unique within a shard on an index routed by
    /// another field, so nothing past that point could look it up safely.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<serde_json::Value>,
}

/// What one segment produces. `Send + 'static`, so it carries no column readers.
///
/// Serialisable because a search that spans nodes sends these rather than
/// finished results, for the reason the shards of one node do: a finished
/// `terms` has been cut to `size`, and a bucket below one node's cut can still
/// belong in the answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AggFruit {
    Terms(#[serde(with = "pairs")] HashMap<AggKey, u64>),
    /// Documents, with their ids already resolved.
    ///
    /// Resolution happens at harvest while the segment reader is still in
    /// scope, because a `Candidate`'s `id_ord` is a segment-local ordinal and
    /// means nothing once it leaves. By the time a fruit crosses a shard
    /// boundary it carries real ids, so merging is just re-offering.
    TopHits {
        hits: Vec<TopHit>,
        /// Matching documents in this bucket, which is not `hits.len()` once
        /// `size` cuts it.
        total: u64,
    },
    DateHistogram(HashMap<i64, u64>),
    Percentiles(crate::sketch::Percentiles),
    Range(Vec<u64>),
    Cardinality(HashSet<AggKey>),
    ValueCount(u64),
    Stats(StatsAcc),
    Filter {
        doc_count: u64,
        children: AggFruits,
    },
    /// Buckets the request listed, by position: those of `filters`, and of a
    /// `range` with sub-aggregations.
    Filters(Vec<(u64, AggFruits)>),
    TermsNested {
        #[serde(with = "pairs")]
        buckets: HashMap<AggKey, (u64, AggFruits)>,
        overflow: bool,
    },
    DateHistogramNested {
        buckets: HashMap<i64, (u64, AggFruits)>,
        overflow: bool,
    },
}

/// A map as a list of pairs, because a JSON object's keys are strings and an
/// [`AggKey`] is not one.
mod pairs {
    use super::{AggKey, HashMap};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer, V: Serialize>(
        map: &HashMap<AggKey, V>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        s.collect_seq(map)
    }

    pub fn deserialize<'de, D: Deserializer<'de>, V: Deserialize<'de>>(
        d: D,
    ) -> Result<HashMap<AggKey, V>, D::Error> {
        Ok(Vec::<(AggKey, V)>::deserialize(d)?.into_iter().collect())
    }
}

/// One segment's results for a whole aggregation level, in plan order.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AggFruits(pub Vec<AggFruit>);

impl AggFruits {
    /// Every `top_hits` document in the tree, for filling in the bodies.
    pub fn top_hits_mut(&mut self) -> Vec<&mut TopHit> {
        let mut out = Vec::new();
        self.push_top_hits(&mut out);
        out
    }

    fn absorb(&mut self, other: AggFruits) {
        for (slot, value) in self.0.iter_mut().zip(other.0) {
            slot.merge(value);
        }
    }

    fn push_top_hits<'a>(&'a mut self, out: &mut Vec<&'a mut TopHit>) {
        for fruit in &mut self.0 {
            match fruit {
                AggFruit::TopHits { hits, .. } => out.extend(hits),
                AggFruit::Filter { children, .. } => children.push_top_hits(out),
                AggFruit::Filters(buckets) => {
                    for (_, children) in buckets {
                        children.push_top_hits(out);
                    }
                }
                AggFruit::TermsNested { buckets, .. } => {
                    for (_, children) in buckets.values_mut() {
                        children.push_top_hits(out);
                    }
                }
                AggFruit::DateHistogramNested { buckets, .. } => {
                    for (_, children) in buckets.values_mut() {
                        children.push_top_hits(out);
                    }
                }
                _ => {}
            }
        }
    }
}

/// Add one bucket's count and sub-aggregations to those already under `key`.
fn add_bucket<K: std::hash::Hash + Eq>(
    into: &mut HashMap<K, (u64, AggFruits)>,
    key: K,
    (count, fruits): (u64, AggFruits),
) {
    match into.entry(key) {
        Entry::Occupied(mut e) => {
            let (have, children) = e.get_mut();
            *have += count;
            children.absorb(fruits);
        }
        Entry::Vacant(e) => {
            e.insert((count, fruits));
        }
    }
}

impl AggFruit {
    fn merge(&mut self, other: AggFruit) {
        match (self, other) {
            (AggFruit::Percentiles(a), AggFruit::Percentiles(b)) => a.merge(&b),
            (AggFruit::DateHistogram(a), AggFruit::DateHistogram(b)) => {
                for (k, n) in b {
                    *a.entry(k).or_insert(0) += n;
                }
            }
            (AggFruit::Terms(a), AggFruit::Terms(b)) => {
                for (k, n) in b {
                    *a.entry(k).or_insert(0) += n;
                }
            }
            (AggFruit::Range(a), AggFruit::Range(b)) => {
                for (slot, n) in a.iter_mut().zip(b) {
                    *slot += n;
                }
            }
            (AggFruit::Cardinality(a), AggFruit::Cardinality(b)) => a.extend(b),
            (AggFruit::ValueCount(a), AggFruit::ValueCount(b)) => *a += b,
            (
                AggFruit::TopHits { hits, total },
                AggFruit::TopHits {
                    hits: b_hits,
                    total: b_total,
                },
            ) => {
                // Ids are already resolved on both sides, so this is a
                // straight merge rather than anything segment-aware. Not
                // truncated here: `size` lives on the spec, and render has
                // it. The quantity held meanwhile is segments (or shards)
                // times `size`, which is what the cost limiter already
                // counted.
                *total += b_total;
                hits.extend(b_hits);
                hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
            }
            (AggFruit::Stats(a), AggFruit::Stats(b)) => a.merge(&b),
            (
                AggFruit::Filter {
                    doc_count,
                    children,
                },
                AggFruit::Filter {
                    doc_count: b_count,
                    children: b_children,
                },
            ) => {
                *doc_count += b_count;
                children.absorb(b_children);
            }
            (
                AggFruit::TermsNested {
                    buckets: a,
                    overflow,
                },
                AggFruit::TermsNested {
                    buckets: b,
                    overflow: b_overflow,
                },
            ) => {
                *overflow |= b_overflow;
                for (key, bucket) in b {
                    add_bucket(a, key, bucket);
                }
            }
            (
                AggFruit::DateHistogramNested {
                    buckets: a,
                    overflow,
                },
                AggFruit::DateHistogramNested {
                    buckets: b,
                    overflow: b_overflow,
                },
            ) => {
                *overflow |= b_overflow;
                for (key, bucket) in b {
                    add_bucket(a, key, bucket);
                }
            }
            (AggFruit::Filters(a), AggFruit::Filters(b)) => {
                for ((count, children), (b_count, b_children)) in a.iter_mut().zip(b) {
                    *count += b_count;
                    children.absorb(b_children);
                }
            }
            _ => {}
        }
    }
}

impl SegAgg {
    fn kind(&self) -> &'static str {
        match self {
            SegAgg::Terms(_) => "terms",
            SegAgg::DateHistogram(_) => "date_histogram",
            SegAgg::Percentiles(_) => "percentiles",
            SegAgg::Range(_) => "range",
            SegAgg::Cardinality(_) => "cardinality",
            SegAgg::ValueCount(_) => "value_count",
            SegAgg::Stats(_) => "stats",
            SegAgg::TopHits(..) => "top_hits",
            SegAgg::Filter { .. } => "filter",
            SegAgg::Filters(_) => "filters",
            SegAgg::TermsNested { .. } => "terms",
            SegAgg::RangeNested(_) => "range",
            SegAgg::DateHistogramNested { .. } => "date_histogram",
        }
    }
}

/// Per-segment term counts.
///
/// A keyword column numbers its terms 0..n within the segment, densely, so
/// counting them is an array index rather than a hash. That is the whole
/// difference between this and a map, and on a terms aggregation it is most
/// of the cost: the count is bumped once per value per document, and hashing
/// each one was the largest remaining item after the sort key.
///
/// The map is kept for the cases the array cannot serve: numeric and boolean
/// keys, which are values rather than ordinals and are not dense, and a
/// dictionary so large that an array of counters would cost more memory than
/// the hashing saves. A field with one distinct value per document -- an id,
/// a URL -- is exactly that case, and is also the case where a terms
/// aggregation is a mistake, so it is not worth paying for in advance.
enum TermCounts {
    /// Indexed by term ordinal. Mostly zeroes on a selective query, which
    /// costs a scan at the end rather than a hash per document.
    Ords(Vec<u64>),
    Keys(SegMap<SegKey, u64>),
}

impl TermCounts {
    /// Above this many distinct terms in one segment, count with the map.
    ///
    /// 8 MiB of counters at eight bytes each. Chosen so that a field someone
    /// aggregates on by mistake cannot allocate unboundedly, not from a
    /// measurement: the array is faster everywhere below it.
    const MAX_ORDS: u64 = 1 << 20;

    fn len(&self) -> usize {
        match self {
            TermCounts::Ords(counts) => counts.len(),
            TermCounts::Keys(counts) => counts.len(),
        }
    }

    /// Every term that was actually counted, as (key, count).
    fn drain(&self) -> Box<dyn Iterator<Item = (SegKey, u64)> + '_> {
        match self {
            // Skipping the zeroes here rather than when resolving: resolving
            // an ordinal reads the dictionary, and on a selective query most
            // of this array is zero.
            TermCounts::Ords(counts) => Box::new(
                counts
                    .iter()
                    .enumerate()
                    .filter(|(_, n)| **n > 0)
                    .map(|(ord, n)| (SegKey::Ord(ord as u64), *n)),
            ),
            TermCounts::Keys(counts) => Box::new(counts.iter().map(|(k, n)| (k.clone(), *n))),
        }
    }
}

/// Pick a counter for one terms aggregation in one segment.
///
/// Dense ordinals when the column is a dictionary and small enough to index
/// directly; the map otherwise. Decided once per segment rather than per
/// document, so the hot loop only has a branch on which variant it holds.
/// The inverted index a `terms` aggregation on `name` can be answered from.
///
/// Only a keyword field qualifies, and only an indexed one. A keyword is written
/// to the inverted index whole, so its terms are exactly the values a `terms`
/// aggregation groups by, and the document frequency of a term is exactly the
/// bucket's `doc_count`. A text field is analysed into tokens, which are not the
/// values anybody asked to group by, so it gets `None` and the walk.
fn term_dictionary_field(env: &EvalEnv, name: &str) -> Option<tantivy::schema::Field> {
    let def = env.schema.fields.iter().find(|f| f.name == name)?;
    if !def.indexed {
        return None;
    }
    if !matches!(def.ftype, wagon_core::schema::FieldType::Keyword { .. }) {
        return None;
    }
    env.fields.field(name)
}

fn terms_counter(ff: &SegmentFastFields, slot: usize) -> TermCounts {
    match ff.column(slot) {
        Some(FastColumn::Str(c)) => {
            let n = c.dictionary().num_terms() as u64;
            if n <= TermCounts::MAX_ORDS {
                return TermCounts::Ords(vec![0; n as usize]);
            }
            TermCounts::Keys(SegMap::default())
        }
        _ => TermCounts::Keys(SegMap::default()),
    }
}

enum SegAgg {
    Terms(TermCounts),
    /// Top-k for one bucket of one segment.
    ///
    /// `BoundedTop` is what the main hit path uses, so the admission rule,
    /// the threshold check and the tie-break are the same code rather than a
    /// second implementation that agrees until it does not.
    /// The best documents, and how many were offered: the buffer prunes as it
    /// fills, so its own length is neither.
    TopHits(BoundedTop, u64),
    DateHistogram(HashMap<i64, u64>),
    Percentiles(crate::sketch::Percentiles),
    Range(Vec<u64>),
    Cardinality(SegSet<SegKey>),
    ValueCount(u64),
    Stats(StatsAcc),
    Filter {
        pred: Box<dyn DocPredicate>,
        doc_count: u64,
        children: Box<SegAggs>,
    },
    Filters(Vec<(Box<dyn DocPredicate>, u64, Box<SegAggs>)>),
    /// A bucket per distinct value, each with its own sub-aggregation state.
    ///
    /// Keyed by the segment's own representation and resolved to a real value
    /// at harvest, the same way the keyed `terms` path does it, because two
    /// segments number their terms differently and only the resolved key can
    /// say two buckets are the same bucket.
    TermsNested {
        /// The fast fields this segment's buckets are built from. `collect`
        /// is handed a borrow, and a new bucket's accumulators need the
        /// shared handle, so the state keeps it.
        ff: Arc<SegmentFastFields>,
        buckets: HashMap<SegKey, (u64, SegAggs)>,
        /// Set when the bucket ceiling was reached. Carried rather than
        /// acted on here, because `collect` cannot fail: a half-counted
        /// answer must not be returned as a whole one.
        overflow: bool,
    },
    RangeNested(Vec<(u64, SegAggs)>),
    /// As [`SegAgg::TermsNested`], keyed by where each bucket starts.
    DateHistogramNested {
        ff: Arc<SegmentFastFields>,
        buckets: HashMap<i64, (u64, SegAggs)>,
        overflow: bool,
    },
}

/// How many buckets one `terms` or `date_histogram` with sub-aggregations may
/// open in a segment before the request is refused.
///
/// Without them a bucket is a counter per value, which is cheap enough to let run.
/// Sub-aggregations keep a whole accumulator set per value, so a high
/// cardinality field turns into memory fast. Refusing is better than an
/// out-of-memory kill, and saying the number is better than refusing quietly.
const MAX_NESTED_BUCKETS: usize = 65_536;

/// One segment's aggregation state.
pub struct SegAggs {
    nodes: Vec<SegAgg>,
}

impl AggsPlan {
    /// Turn one segment's state into fruit the other segments' can be merged with.
    ///
    /// This is where term ordinals stop being segment-local: `terms` and `cardinality`
    /// count by ordinal while collecting, so every one of them has to be resolved
    /// against the dictionary that produced it before it can meet another segment's.
    /// Two ordinals never name the same term, so resolution cannot merge buckets --
    /// but it is still summed rather than inserted, so that a term a dictionary cannot
    /// resolve loses its bucket instead of silently replacing another.
    fn harvest_segment(
        &self,
        state: SegAggs,
        ff: &SegmentFastFields,
        eval: &SegmentEval,
    ) -> AggFruits {
        AggFruits(
            state
                .nodes
                .into_iter()
                .zip(self.specs.iter())
                .map(|(node, (_, spec))| match (node, spec) {
                    (SegAgg::Percentiles(p), AggSpec::Percentiles { .. }) => {
                        AggFruit::Percentiles(p)
                    }
                    (SegAgg::DateHistogram(h), AggSpec::DateHistogram { .. }) => {
                        // Bucket keys are epoch milliseconds, which mean the same
                        // thing in every segment, so unlike a term ordinal there
                        // is nothing to resolve.
                        AggFruit::DateHistogram(h)
                    }
                    (SegAgg::TopHits(top, total), AggSpec::TopHits { .. }) => {
                        // Ids are resolved here and nowhere later: `id_ord`
                        // is a term ordinal in *this* segment's dictionary
                        // and is meaningless once the reader goes out of
                        // scope. Batched through the same call the hit path
                        // uses, with the per-document fallback for a segment
                        // whose dictionary cannot answer in bulk.
                        let mut hits = top.finish();
                        resolve_candidate_ids(&mut hits, eval);
                        AggFruit::TopHits {
                            hits: hits
                                .into_iter()
                                .map(|c| TopHit {
                                    id: c.id,
                                    score: c.score,
                                    source: None,
                                })
                                .collect(),
                            total,
                        }
                    }
                    (SegAgg::Terms(counts), AggSpec::Terms { slot, .. }) => {
                        let mut out: HashMap<AggKey, u64> = HashMap::with_capacity(counts.len());
                        for (k, n) in counts.drain() {
                            if let Some(k) = k.resolve(ff, *slot) {
                                *out.entry(k).or_insert(0) += n;
                            }
                        }
                        AggFruit::Terms(out)
                    }
                    (SegAgg::Cardinality(seen), AggSpec::Cardinality { slot, .. }) => {
                        AggFruit::Cardinality(
                            seen.into_iter()
                                .filter_map(|k| k.resolve(ff, *slot))
                                .collect(),
                        )
                    }
                    (SegAgg::Range(counts), _) => AggFruit::Range(counts),
                    (SegAgg::ValueCount(n), _) => AggFruit::ValueCount(n),
                    (SegAgg::Stats(acc), _) => AggFruit::Stats(acc),
                    (
                        SegAgg::Filter {
                            doc_count,
                            children,
                            ..
                        },
                        AggSpec::Filter { children: plan, .. },
                    ) => AggFruit::Filter {
                        doc_count,
                        children: plan.harvest_segment(*children, ff, eval),
                    },
                    (SegAgg::Filters(nodes), AggSpec::Filters { children: plan, .. }) => {
                        AggFruit::Filters(
                            nodes
                                .into_iter()
                                .map(|(_, count, children)| {
                                    (count, plan.harvest_segment(*children, ff, eval))
                                })
                                .collect(),
                        )
                    }
                    (
                        SegAgg::TermsNested {
                            buckets, overflow, ..
                        },
                        AggSpec::TermsNested { slot, children, .. },
                    ) => {
                        // Two segments number the same value differently, so
                        // the key has to become the value itself before the
                        // segments can be merged.
                        let mut out: HashMap<AggKey, (u64, AggFruits)> =
                            HashMap::with_capacity(buckets.len());
                        for (key, (count, state)) in buckets {
                            let Some(key) = key.resolve(ff, *slot) else {
                                continue;
                            };
                            let fruits = children.harvest_segment(state, ff, eval);
                            add_bucket(&mut out, key, (count, fruits));
                        }
                        AggFruit::TermsNested {
                            buckets: out,
                            overflow,
                        }
                    }
                    (SegAgg::RangeNested(buckets), AggSpec::RangeNested { children, .. }) => {
                        AggFruit::Filters(
                            buckets
                                .into_iter()
                                .map(|(n, state)| (n, children.harvest_segment(state, ff, eval)))
                                .collect(),
                        )
                    }
                    (
                        SegAgg::DateHistogramNested {
                            buckets, overflow, ..
                        },
                        AggSpec::DateHistogramNested { children, .. },
                    ) => AggFruit::DateHistogramNested {
                        buckets: buckets
                            .into_iter()
                            .map(|(key, (n, state))| {
                                (key, (n, children.harvest_segment(state, ff, eval)))
                            })
                            .collect(),
                        overflow,
                    },
                    // `for_segment` builds one node per spec, in order, so the pairs
                    // above are exhaustive in practice.
                    (node, _) => {
                        unreachable!("aggregation state {} does not match its spec", node.kind())
                    }
                })
                .collect(),
        )
    }
}

/// Runs an [`AggsPlan`] over the matching documents.
///
/// Usable on its own (`searcher.search(&query, &collector)`), but a search that also
/// wants hits should go through [`crate::SearchCollector`] so both share one pass.
pub struct AggsCollector {
    plan: Arc<AggsPlan>,
    env: Arc<EvalEnv>,
    deadline: Arc<Deadline>,
    /// Whether the query this collector runs under matches every document.
    ///
    /// Set by the caller that compiled the query, because only it knows. It is
    /// half of what lets a segment be counted straight from its columns; the
    /// other half, that the segment has no deletes, is checked per segment.
    matches_every_doc: bool,
    /// Where `merge_fruits` leaves a `WagonError` on its way out.
    ///
    /// Tantivy's collector trait returns `tantivy::Result`, so an error
    /// raised while merging can only leave as a `TantivyError`, and the one
    /// place that converts those calls every one of them internal. A request
    /// asking for more buckets than the limit allows is the caller's mistake
    /// and deserves a 400, not a 500 blaming the server; stashing the real
    /// error keeps its status instead of recovering it by matching on the
    /// text of a message.
    failure: Arc<Mutex<Option<wagon_core::WagonError>>>,
}

impl AggsCollector {
    /// See [`AggsPlan::needs_score`].
    pub(crate) fn needs_score(&self) -> bool {
        self.plan.needs_score()
    }

    pub fn new(plan: Arc<AggsPlan>, env: Arc<EvalEnv>, deadline: Arc<Deadline>) -> Self {
        AggsCollector {
            plan,
            env,
            deadline,
            matches_every_doc: false,
            failure: Arc::new(Mutex::new(None)),
        }
    }

    /// Record an error raised while merging, so the caller can answer with
    /// its real status. See [`AggsCollector::take_failure`].
    pub fn stash_failure(&self, e: wagon_core::WagonError) {
        *self.failure.lock().unwrap() = Some(e);
    }

    /// The error `merge_fruits` raised, if it raised one.
    ///
    /// The caller reads this after a failed search to answer with the real
    /// status rather than a blanket 500.
    pub fn take_failure(&self) -> Option<wagon_core::WagonError> {
        self.failure.lock().unwrap().take()
    }

    /// Declare that the query matches every document in the index.
    ///
    /// Wrong here means wrong answers, not slow ones: it lets a terms
    /// aggregation count whole columns without checking which documents the
    /// rows belong to. The default is `false`, so a caller that does not know
    /// gets the walk.
    pub fn matching_every_doc(mut self, yes: bool) -> Self {
        self.matches_every_doc = yes;
        self
    }

    /// Open a child against fast-field columns the caller already holds.
    pub(crate) fn open_segment(
        &self,
        reader: &SegmentReader,
        ff: Arc<SegmentFastFields>,
    ) -> Result<AggsSegmentCollector> {
        AggsSegmentCollector::open(self.plan.clone(), self.env.clone(), reader, ff)
    }

    pub(crate) fn plan(&self) -> &Arc<AggsPlan> {
        &self.plan
    }
}

/// A segment's aggregation collector.
pub struct AggsSegmentCollector {
    plan: Arc<AggsPlan>,
    state: SegAggs,
    ff: Arc<SegmentFastFields>,
    eval: SegmentEval,
    timed_out: bool,
}

impl AggsSegmentCollector {
    /// Count this whole segment straight from its columns, skipping the walk.
    ///
    /// Returns `false`, having counted nothing, if this plan cannot be answered
    /// that way — the caller then drives the segment a document at a time as
    /// usual. See [`AggsPlan::scan_all`] for what the caller must have
    /// established before calling this: the query matches every document, and
    /// the segment has no deletes.
    pub fn scan_whole_segment(&mut self, reader: &SegmentReader) -> bool {
        // The inverted index first: a `terms` aggregation is already recorded
        // there as document frequencies, which is a pass over the distinct
        // values rather than over the corpus.
        if self
            .plan
            .count_from_term_dictionary(&mut self.state, reader)
        {
            return true;
        }
        self.plan.scannable()
            && self
                .plan
                .scan_all(&mut self.state, reader.max_doc(), &self.ff)
    }

    pub(crate) fn open(
        plan: Arc<AggsPlan>,
        env: Arc<EvalEnv>,
        reader: &SegmentReader,
        ff: Arc<SegmentFastFields>,
    ) -> Result<Self> {
        let state = plan.for_segment(reader, &ff)?;
        Ok(AggsSegmentCollector {
            plan,
            state,
            eval: SegmentEval::new(env, ff.clone()),
            ff,
            timed_out: false,
        })
    }
}

impl AggsSegmentCollector {
    pub(crate) fn mark_timed_out(&mut self) {
        self.timed_out = true;
    }
}

impl SegmentCollector for AggsSegmentCollector {
    type Fruit = (AggFruits, bool);

    fn collect(&mut self, doc: u32, score: f32) {
        self.eval.position(doc, score);
        self.plan
            .collect(&mut self.state, doc, &self.ff, &self.eval);
    }

    fn harvest(self) -> Self::Fruit {
        let AggsSegmentCollector {
            plan,
            state,
            ff,
            eval,
            ..
        } = self;
        let fruits = plan.harvest_segment(state, &ff, &eval);
        (fruits, self.timed_out)
    }
}

impl Collector for AggsCollector {
    type Fruit = (BTreeMap<String, serde_json::Value>, bool);
    type Child = AggsSegmentCollector;

    fn for_segment(
        &self,
        _ord: SegmentOrdinal,
        reader: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        let ff = Arc::new(
            SegmentFastFields::open(&self.env.fields, reader)
                .map_err(|e| tantivy::TantivyError::InvalidArgument(e.to_string()))?,
        );
        self.open_segment(reader, ff)
            .map_err(|e| tantivy::TantivyError::InvalidArgument(e.to_string()))
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn collect_segment(
        &self,
        weight: &dyn Weight,
        ord: SegmentOrdinal,
        reader: &SegmentReader,
    ) -> tantivy::Result<<Self::Child as SegmentCollector>::Fruit> {
        let mut child = self.for_segment(ord, reader)?;
        // A whole segment, counted from its columns rather than walked. Needs
        // the query to match everything and the segment to have no deletes: a
        // deleted document still has its rows in the column, and the scan has
        // no way to leave them out.
        if self.matches_every_doc
            && reader.alive_bitset().is_none()
            && self.plan.scannable()
            && self
                .plan
                .scan_all(&mut child.state, reader.max_doc(), &child.ff)
        {
            return Ok(child.harvest());
        }
        child.timed_out = drive_segment(&mut child, weight, reader, &self.deadline, false)?;
        Ok(child.harvest())
    }

    fn merge_fruits(&self, fruits: Vec<(AggFruits, bool)>) -> tantivy::Result<Self::Fruit> {
        let timed_out = fruits.iter().any(|(_, t)| *t);
        let merged = self
            .plan
            .merge(fruits.into_iter().map(|(f, _)| f).collect())
            .map_err(|e| {
                let msg = e.to_string();
                *self.failure.lock().unwrap() = Some(e);
                tantivy::TantivyError::InvalidArgument(msg)
            })?;
        Ok((merged, timed_out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_of_nothing_is_counted_not_guessed() {
        let acc = StatsAcc::default();
        assert_eq!(
            acc.to_json(),
            json!({"count": 0, "min": null, "max": null, "sum": 0.0, "avg": null})
        );
    }

    #[test]
    fn stats_merge_matches_a_single_pass() {
        let mut a = StatsAcc::default();
        let mut b = StatsAcc::default();
        let mut whole = StatsAcc::default();
        for v in [3.0, -1.0, 7.5] {
            a.push(v);
            whole.push(v);
        }
        for v in [10.0, 0.5] {
            b.push(v);
            whole.push(v);
        }
        a.merge(&b);
        assert_eq!(a.count, whole.count);
        assert_eq!(a.min, whole.min);
        assert_eq!(a.max, whole.max);
        assert!((a.sum - whole.sum).abs() < 1e-9);
    }

    #[test]
    fn range_keys_name_open_sides_with_a_star() {
        assert_eq!(
            range_key(&RangeBucket {
                key: None,
                from: None,
                to: Some(10.0)
            }),
            "*-10"
        );
        assert_eq!(
            range_key(&RangeBucket {
                key: None,
                from: Some(10.0),
                to: None
            }),
            "10-*"
        );
    }
}
