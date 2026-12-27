//! The one collector a search actually runs.
//!
//! Hits and aggregations come from the same matching documents, so they are
//! collected in one pass over one set of opened fast-field columns. Tantivy's tuple
//! collectors would compose them, but a tuple uses the default `collect_segment`,
//! which cannot be stopped at a deadline, and each member would open the segment's
//! columns again. This collector does both jobs itself.

use crate::aggs::{AggFruits, AggsCollector, AggsSegmentCollector};
use crate::candidate::Candidate;
use crate::collapse::{CollapseCollector, CollapseSegmentCollector, CollapsedHits};
use crate::deadline::Deadline;
use crate::drive::drive_segment;
use crate::fields::SegmentFastFields;
use crate::top_hits::{TopHits, TopHitsCollector, TopHitsSegmentCollector};
use std::collections::BTreeMap;
use std::sync::Arc;
use tantivy::collector::{Collector, SegmentCollector};
use tantivy::query::Weight;
use tantivy::{SegmentOrdinal, SegmentReader};
use wagon_index::FieldMap;

/// Everything one search collects.
pub struct Collected {
    pub top: Option<TopHits>,
    pub collapsed: Option<CollapsedHits>,
    pub aggs: BTreeMap<String, serde_json::Value>,
    /// The aggregation fruits, unrendered, when the caller asked for them.
    ///
    /// One shard's rendered aggregations cannot be merged with another's:
    /// a `terms` result has already been cut to `size`, and a bucket that
    /// fell outside one shard's cut may belong in the global answer. The
    /// fruits have not been cut, so merging *them* is exact. A caller
    /// fanning a query over several shards takes these instead of `aggs`,
    /// concatenates them, and renders once -- see
    /// [`crate::SearchOutcome`].
    pub agg_parts: Option<(Arc<crate::aggs::AggsPlan>, Vec<AggFruits>)>,
    pub timed_out: bool,
}

impl Collected {
    /// Matching documents, however the hits were shaped.
    pub fn total(&self) -> usize {
        self.top
            .as_ref()
            .map(|t| t.total)
            .or_else(|| self.collapsed.as_ref().map(|c| c.total))
            .unwrap_or(0)
    }
}

/// Hits plus aggregations in one pass.
pub struct SearchCollector {
    fields: Arc<FieldMap>,
    top: Option<TopHitsCollector>,
    collapse: Option<CollapseCollector>,
    aggs: Option<AggsCollector>,
    /// Hand back unrendered fruits rather than rendered aggregations.
    defer_aggs: bool,
    deadline: Arc<Deadline>,
    /// Whether the query matches every document. See
    /// [`SearchCollector::matching_every_doc`].
    matches_every_doc: bool,
    /// Whether the query itself needs scores. See
    /// [`Query::matches_by_score`](wagon_core::Query::matches_by_score).
    query_needs_score: bool,
}

impl SearchCollector {
    /// Score even when nothing the request returns is ordered by score.
    pub fn scoring_for_query(mut self, yes: bool) -> Self {
        self.query_needs_score = yes;
        self
    }

    /// The error the aggregation collector raised, if any. See
    /// [`AggsCollector::take_failure`].
    pub fn take_agg_failure(&self) -> Option<wagon_core::WagonError> {
        self.aggs.as_ref().and_then(|a| a.take_failure())
    }

    pub fn new(fields: Arc<FieldMap>, deadline: Arc<Deadline>) -> Self {
        SearchCollector {
            fields,
            top: None,
            collapse: None,
            aggs: None,
            defer_aggs: false,
            deadline,
            matches_every_doc: false,
            query_needs_score: false,
        }
    }

    /// Declare that the query matches every document in the index.
    ///
    /// Only the caller that compiled the query knows this, and getting it wrong
    /// gives wrong answers rather than slow ones, so the default is `false` and
    /// a caller that is unsure should leave it alone.
    pub fn matching_every_doc(mut self, yes: bool) -> Self {
        self.matches_every_doc = yes;
        self
    }

    pub fn with_top_hits(mut self, top: TopHitsCollector) -> Self {
        self.top = Some(top);
        self
    }

    pub fn with_collapse(mut self, collapse: CollapseCollector) -> Self {
        self.collapse = Some(collapse);
        self
    }

    pub fn with_aggs(mut self, aggs: AggsCollector) -> Self {
        self.aggs = Some(aggs);
        self
    }

    /// Collect aggregations but do not render them; see
    /// [`Collected::agg_parts`].
    pub fn with_deferred_aggs(mut self) -> Self {
        self.defer_aggs = true;
        self
    }
}

type SegFruit = (
    Option<(usize, Vec<Candidate>, bool)>,
    Option<(
        usize,
        Vec<(crate::collapse::GroupKey, Vec<Candidate>)>,
        bool,
    )>,
    Option<(AggFruits, bool)>,
);

/// One segment's share of a whole search.
pub struct SearchSegmentCollector {
    top: Option<TopHitsSegmentCollector>,
    collapse: Option<CollapseSegmentCollector>,
    aggs: Option<AggsSegmentCollector>,
}

impl SegmentCollector for SearchSegmentCollector {
    type Fruit = SegFruit;

    fn collect(&mut self, doc: u32, score: f32) {
        if let Some(top) = &mut self.top {
            top.collect(doc, score);
        }
        if let Some(collapse) = &mut self.collapse {
            collapse.collect(doc, score);
        }
        if let Some(aggs) = &mut self.aggs {
            aggs.collect(doc, score);
        }
    }

    fn harvest(self) -> Self::Fruit {
        (
            self.top.map(SegmentCollector::harvest),
            self.collapse.map(SegmentCollector::harvest),
            self.aggs.map(SegmentCollector::harvest),
        )
    }
}

impl Collector for SearchCollector {
    type Fruit = Collected;
    type Child = SearchSegmentCollector;

    fn for_segment(
        &self,
        ord: SegmentOrdinal,
        reader: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        // Opened once here and shared by every part of the search.
        let ff = Arc::new(
            SegmentFastFields::open(&self.fields, reader)
                .map_err(|e| tantivy::TantivyError::InvalidArgument(e.to_string()))?,
        );
        Ok(SearchSegmentCollector {
            top: self.top.as_ref().map(|c| c.open_segment(ord, ff.clone())),
            collapse: self
                .collapse
                .as_ref()
                .map(|c| c.open_segment(ord, ff.clone())),
            aggs: match &self.aggs {
                Some(c) => Some(
                    c.open_segment(reader, ff)
                        .map_err(|e| tantivy::TantivyError::InvalidArgument(e.to_string()))?,
                ),
                None => None,
            },
        })
    }

    fn requires_scoring(&self) -> bool {
        self.query_needs_score
            || self.aggs.as_ref().is_some_and(AggsCollector::needs_score)
            || self.top.as_ref().is_some_and(|c| c.sort().needs_score())
            || self
                .collapse
                .as_ref()
                .is_some_and(|c| c.sort().needs_score())
    }

    fn collect_segment(
        &self,
        weight: &dyn Weight,
        ord: SegmentOrdinal,
        reader: &SegmentReader,
    ) -> tantivy::Result<SegFruit> {
        let scoring = self.requires_scoring();
        let mut child = self.for_segment(ord, reader)?;
        // An aggregation-only request over everything -- `size: 0` with a query
        // that matches the whole index -- never looks at a document, only at
        // columns, so it does not need the segment walked. Deletes rule it out:
        // a deleted document's rows are still in the column and the scan cannot
        // tell them apart.
        //
        // `size: 0` still builds a top-hits collector, because the response
        // carries the number of matches whether or not it carries any hit. That
        // collector is the only reason the walk would be needed, and when the
        // query matches everything and nothing is deleted the number it would
        // have arrived at is the segment's length. So it is told, and the walk
        // is skipped.
        if self.matches_every_doc
            && child.collapse.is_none()
            && reader.alive_bitset().is_none()
            && self.top.as_ref().is_none_or(|t| !t.wants_hits())
        {
            let max_doc = reader.max_doc();
            if let Some(a) = &mut child.aggs {
                if a.scan_whole_segment(reader) {
                    if let Some(t) = &mut child.top {
                        t.count_matches_unseen(max_doc as usize);
                    }
                    return Ok(child.harvest());
                }
            }
        }
        if drive_segment(&mut child, weight, reader, &self.deadline, scoring)? {
            if let Some(c) = &mut child.top {
                c.mark_timed_out();
            }
            if let Some(c) = &mut child.collapse {
                c.mark_timed_out();
            }
            if let Some(c) = &mut child.aggs {
                c.mark_timed_out();
            }
        }
        Ok(child.harvest())
    }

    fn merge_fruits(&self, fruits: Vec<SegFruit>) -> tantivy::Result<Collected> {
        let mut top_fruits = Vec::new();
        let mut collapse_fruits = Vec::new();
        let mut agg_fruits = Vec::new();
        for (t, c, a) in fruits {
            top_fruits.extend(t);
            collapse_fruits.extend(c);
            agg_fruits.extend(a);
        }

        let top = match &self.top {
            Some(c) => Some(c.merge_fruits(top_fruits)?),
            None => None,
        };
        let collapsed = match &self.collapse {
            Some(c) => Some(c.merge_fruits(collapse_fruits)?),
            None => None,
        };
        let mut agg_parts = None;
        let (aggs, aggs_timed_out) = match &self.aggs {
            Some(c) => {
                let timed_out = agg_fruits.iter().any(|(_, t)| *t);
                let fruits: Vec<AggFruits> = agg_fruits.into_iter().map(|(f, _)| f).collect();
                if self.defer_aggs {
                    // The caller is merging across shards and will render
                    // once, over every shard's fruits together.
                    agg_parts = Some((Arc::clone(c.plan()), fruits));
                    (BTreeMap::new(), timed_out)
                } else {
                    (
                        c.plan().merge(fruits).map_err(|e| {
                            let msg = e.to_string();
                            c.stash_failure(e);
                            tantivy::TantivyError::InvalidArgument(msg)
                        })?,
                        timed_out,
                    )
                }
            }
            None => (BTreeMap::new(), false),
        };

        let timed_out = aggs_timed_out
            || top.as_ref().is_some_and(|t| t.timed_out)
            || collapsed.as_ref().is_some_and(|c| c.timed_out)
            || self.deadline.is_expired();

        Ok(Collected {
            top,
            collapsed,
            aggs,
            agg_parts,
            timed_out,
        })
    }
}
