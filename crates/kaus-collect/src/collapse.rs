//! Collapse: one hit per group, with optional inner hits.
//!
//! # The cross-segment merge, and the bug that lives in it
//!
//! The obvious implementation picks the best document per group **per segment**,
//! keeps the top `size` of those per segment, and merges. It passes every
//! single-segment test and is wrong, in two separate ways, as soon as a group's
//! documents are spread across segments:
//!
//! 1. **A group's best document can live in any segment.** If each segment keeps only
//!    its own best for a group and the merge takes the first one it sees — or takes
//!    a per-segment winner without re-comparing — the returned representative is
//!    whichever segment happened to be visited first, not the best in the index.
//! 2. **A group cannot be pruned per segment.** A segment that holds only weak
//!    documents of group G may hold them *all*; another segment may hold G's best. If
//!    each segment keeps only its own top `size` groups, G is dropped from the first
//!    segment before anyone has seen the second — and because grouping happens before
//!    ranking, there is no threshold a segment can apply locally that is safe.
//!
//! So this collector keeps, per segment, **every** group it saw, each with a bounded
//! buffer of its own best `1 + inner_hits` documents, and does all ranking of and
//! between groups in [`CollapseCollector::merge_fruits`], over the union of every
//! segment's candidates. The memory that costs is proportional to the number of
//! distinct groups in the matching set, which is the honest price of a correct
//! answer; the per-group buffers are what keeps it from being proportional to the
//! number of matching documents.
//!
//! A third trap is quieter. Grouping by the fast field's **term ordinal** is the
//! cheap thing to do, and this collector does it — but term ordinals are assigned
//! per segment, so ordinal 3 in one segment and ordinal 3 in another are usually
//! different strings. Every ordinal is resolved back to its value in `harvest`,
//! before any cross-segment merging happens. The multi-segment test below would fail
//! loudly if that resolution were skipped.
//!
//! # Determinism
//!
//! Documents within a group, and groups against each other, are ordered by the
//! request's sort keys and then by document id. Nothing depends on segment order,
//! so results do not change when segments merge underneath a stable corpus.

use crate::candidate::{BoundedTop, Candidate};
use crate::cursor::AfterPoint;
use crate::deadline::Deadline;
use crate::drive::drive_segment;
use crate::eval::{EvalEnv, SegmentEval};
use crate::fields::{self, AggKey, SegKey, SegmentFastFields};
use crate::sort::{CompiledSort, SegmentSort, SortValue};
use kaus_core::search::Collapse;
use kaus_core::Result;
use std::collections::HashMap;
use std::sync::Arc;
use tantivy::collector::{Collector, SegmentCollector};
use tantivy::query::Weight;
use tantivy::{SegmentOrdinal, SegmentReader};

/// A group's key. `None` is the group of documents that carry no value for the
/// collapse field: they are collapsed together rather than dropped, so a request
/// never silently loses documents to a sparse field.
pub type GroupKey = Option<AggKey>;

/// One collapsed group: its best document, then the next best few.
#[derive(Debug)]
pub struct Group {
    pub key: GroupKey,
    /// Best first. Never empty.
    pub docs: Vec<Candidate>,
}

/// The collapsed window a search returns.
#[derive(Debug)]
pub struct CollapsedHits {
    /// Matching **documents**, not groups. Exact unless the deadline intervened.
    pub total: usize,
    /// Total distinct groups in the matching set.
    pub total_groups: usize,
    pub groups: Vec<Group>,
    pub timed_out: bool,
}

/// Keeps the best document per group, and optionally the next best few.
pub struct CollapseCollector {
    plan: Arc<SegmentSort>,
    env: Arc<EvalEnv>,
    group_slot: usize,
    /// `1 + inner_hits`.
    per_group: usize,
    from: usize,
    size: usize,
    after: Option<Arc<AfterPoint>>,
    deadline: Arc<Deadline>,
}

impl CollapseCollector {
    pub fn new(
        collapse: &Collapse,
        sort: Arc<CompiledSort>,
        env: Arc<EvalEnv>,
        from: usize,
        size: usize,
        deadline: Arc<Deadline>,
    ) -> Result<Self> {
        let group_slot = env.fast_slot(&collapse.field)?;
        let plan = Arc::new(SegmentSort::resolve(sort, &env)?);
        Ok(CollapseCollector {
            plan,
            env,
            group_slot,
            per_group: 1 + collapse.inner_hits.unwrap_or(0),
            from,
            size,
            after: None,
            deadline,
        })
    }

    /// Resume after a cursor position.
    ///
    /// The filter is applied to the **group representative** at merge time, not to
    /// each document during collection. Dropping documents during collection would
    /// let a group whose best document was already returned come back with its
    /// second best as a new representative — the same document set, paged twice.
    pub fn after(mut self, after: Arc<AfterPoint>) -> Self {
        self.after = Some(after);
        self.from = 0;
        self
    }

    pub fn sort(&self) -> &Arc<CompiledSort> {
        self.plan.sort()
    }

    /// Open a child against fast-field columns the caller already holds.
    pub(crate) fn open_segment(
        &self,
        ord: SegmentOrdinal,
        ff: Arc<SegmentFastFields>,
    ) -> CollapseSegmentCollector {
        CollapseSegmentCollector::open(
            self.plan.clone(),
            self.env.clone(),
            ff,
            ord,
            self.group_slot,
            self.per_group,
        )
    }
}

/// One segment's groups.
pub struct CollapseSegmentCollector {
    plan: Arc<SegmentSort>,
    eval: SegmentEval,
    ff: Arc<SegmentFastFields>,
    group_slot: usize,
    group_by_ord: bool,
    per_group: usize,
    groups: HashMap<SegKey, BoundedTop>,
    segment: u32,
    total: usize,
    timed_out: bool,
    /// Scratch for the sort key, refilled per document.
    key_buf: Vec<SortValue>,
}

impl CollapseSegmentCollector {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open(
        plan: Arc<SegmentSort>,
        env: Arc<EvalEnv>,
        ff: Arc<SegmentFastFields>,
        segment: u32,
        group_slot: usize,
        per_group: usize,
    ) -> Self {
        let group_by_ord = fields::is_str_column(&ff, group_slot);
        CollapseSegmentCollector {
            eval: SegmentEval::new(env, ff.clone()),
            ff,
            plan,
            group_slot,
            group_by_ord,
            per_group,
            groups: HashMap::new(),
            segment,
            total: 0,
            timed_out: false,
            key_buf: Vec::new(),
        }
    }

    fn group_of(&self, doc: u32) -> SegKey {
        if self.group_by_ord {
            match self.ff.term_ord(self.group_slot, doc) {
                Some(ord) => SegKey::Ord(ord),
                None => SegKey::Missing,
            }
        } else {
            match fields::first_key(&self.ff, self.group_slot, doc) {
                Some(k) => SegKey::Value(k),
                None => SegKey::Missing,
            }
        }
    }
}

impl CollapseSegmentCollector {
    pub(crate) fn mark_timed_out(&mut self) {
        self.timed_out = true;
    }
}

impl SegmentCollector for CollapseSegmentCollector {
    type Fruit = (usize, Vec<(GroupKey, Vec<Candidate>)>, bool);

    fn collect(&mut self, doc: u32, score: f32) {
        self.total += 1;
        let key = self.group_of(doc);
        // Text sort keys stay as segment-local ordinals through collection and are
        // resolved at harvest, like the group key above and for the same reason:
        // one dictionary lookup per surviving document beats one per match.
        self.plan
            .segment_key_into(&mut self.key_buf, doc, score, &self.eval);

        let (eval, segment, per_group, sort) = (
            &self.eval,
            self.segment,
            self.per_group,
            self.plan.sort().clone(),
        );
        self.groups
            .entry(key)
            .or_insert_with(|| BoundedTop::new(sort, per_group))
            .offer_ref(&self.key_buf, score, segment, doc, eval.doc_id_ord(doc));
    }

    fn harvest(self) -> Self::Fruit {
        // Resolve every per-segment term ordinal into the value it names, here,
        // before the fruit leaves the segment. Ordinals from two segments are not
        // comparable and merging them directly is the collapse bug.
        let entries: Vec<(SegKey, Vec<Candidate>)> = self
            .groups
            .into_iter()
            .map(|(key, top)| (key, top.finish()))
            .filter(|(_, docs)| !docs.is_empty())
            .collect();

        // One pass over the group column for every group, rather than a dictionary
        // lookup -- and the block decompression behind it -- per group. A collapse over
        // a high-cardinality field produces thousands of these.
        let mut batch: Vec<(u64, usize)> = entries
            .iter()
            .enumerate()
            .filter_map(|(i, (key, _))| match key {
                SegKey::Ord(ord) => Some((*ord, i)),
                _ => None,
            })
            .collect();
        let mut text = vec![String::new(); entries.len()];
        let batched = !batch.is_empty()
            && self
                .ff
                .resolve_term_ords(self.group_slot, &mut batch, &mut text);

        let mut groups: Vec<(GroupKey, Vec<Candidate>)> = Vec::with_capacity(entries.len());
        let mut sizes: Vec<usize> = Vec::with_capacity(entries.len());
        for (i, (key, docs)) in entries.into_iter().enumerate() {
            let resolved = match key {
                SegKey::Ord(_) if batched => Some(AggKey::Str(std::mem::take(&mut text[i]))),
                key => key.resolve(&self.ff, self.group_slot),
            };
            sizes.push(docs.len());
            groups.push((resolved, docs));
        }

        // And one pass for the documents, across every group at once: resolving them
        // group by group would go back to reading the dictionary out of order.
        let mut flat: Vec<Candidate> = groups
            .iter_mut()
            .flat_map(|(_, docs)| std::mem::take(docs))
            .collect();
        crate::top_hits::resolve_page(&self.plan, &mut flat, &self.eval);
        let mut rest = flat.into_iter();
        for ((_, docs), n) in groups.iter_mut().zip(sizes) {
            *docs = rest.by_ref().take(n).collect();
        }

        (self.total, groups, self.timed_out)
    }
}

impl Collector for CollapseCollector {
    type Fruit = CollapsedHits;
    type Child = CollapseSegmentCollector;

    fn for_segment(
        &self,
        ord: SegmentOrdinal,
        reader: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        let ff = Arc::new(
            SegmentFastFields::open(&self.env.fields, reader)
                .map_err(|e| tantivy::TantivyError::InvalidArgument(e.to_string()))?,
        );
        Ok(self.open_segment(ord, ff))
    }

    fn requires_scoring(&self) -> bool {
        self.plan.sort().needs_score()
    }

    fn collect_segment(
        &self,
        weight: &dyn Weight,
        ord: SegmentOrdinal,
        reader: &SegmentReader,
    ) -> tantivy::Result<<Self::Child as SegmentCollector>::Fruit> {
        let scoring = self.requires_scoring();
        let mut child = self.for_segment(ord, reader)?;
        child.timed_out = drive_segment(&mut child, weight, reader, &self.deadline, scoring)?;
        Ok(child.harvest())
    }

    fn merge_fruits(
        &self,
        fruits: Vec<(usize, Vec<(GroupKey, Vec<Candidate>)>, bool)>,
    ) -> tantivy::Result<CollapsedHits> {
        let sort = self.plan.sort();
        let mut total = 0;
        let mut timed_out = false;
        let mut pooled: HashMap<GroupKey, Vec<Candidate>> = HashMap::new();

        // Union first: every segment's candidates for a group land in one pool
        // before anything is ranked or dropped.
        for (segment_total, groups, segment_timed_out) in fruits {
            total += segment_total;
            timed_out |= segment_timed_out;
            for (key, docs) in groups {
                pooled.entry(key).or_default().extend(docs);
            }
        }

        let mut groups: Vec<Group> = pooled
            .into_iter()
            .map(|(key, mut docs)| {
                docs.sort_by(|a, b| sort.compare_full(a.key(), b.key()));
                docs.truncate(self.per_group);
                Group { key, docs }
            })
            .collect();
        let total_groups = groups.len();

        // Groups rank by their own best document, under the same total order, so
        // the result does not depend on which segment held what.
        groups.sort_by(|a, b| sort.compare_full(a.docs[0].key(), b.docs[0].key()));

        if let Some(after) = &self.after {
            groups.retain(|g| {
                after.accepts(sort, &g.docs[0].sort, &g.docs[0].id) == std::cmp::Ordering::Greater
            });
        }

        let window = if self.from >= groups.len() {
            Vec::new()
        } else {
            let mut g = groups;
            g.drain(..self.from);
            g.truncate(self.size);
            g
        };

        Ok(CollapsedHits {
            total,
            total_groups,
            groups: window,
            timed_out,
        })
    }
}
