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
use kaus_index::FieldMap;
use std::collections::BTreeMap;
use std::sync::Arc;
use tantivy::collector::{Collector, SegmentCollector};
use tantivy::query::Weight;
use tantivy::{SegmentOrdinal, SegmentReader};

/// Everything one search collects.
pub struct Collected {
    pub top: Option<TopHits>,
    pub collapsed: Option<CollapsedHits>,
    pub aggs: BTreeMap<String, serde_json::Value>,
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
    deadline: Arc<Deadline>,
}

impl SearchCollector {
    pub fn new(fields: Arc<FieldMap>, deadline: Arc<Deadline>) -> Self {
        SearchCollector {
            fields,
            top: None,
            collapse: None,
            aggs: None,
            deadline,
        }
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
        self.top.as_ref().is_some_and(|c| c.sort().needs_score())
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
        let (aggs, aggs_timed_out) = match &self.aggs {
            Some(c) => {
                let timed_out = agg_fruits.iter().any(|(_, t)| *t);
                (
                    c.plan()
                        .merge(agg_fruits.into_iter().map(|(f, _)| f).collect()),
                    timed_out,
                )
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
            timed_out,
        })
    }
}
