//! Top-k by an arbitrary list of sort keys.

use crate::candidate::{rank, BoundedTop, Candidate};
use crate::cursor::AfterPoint;
use crate::deadline::Deadline;
use crate::drive::drive_segment;
use crate::eval::{EvalEnv, SegmentEval};
use crate::fields::SegmentFastFields;
use crate::sort::{CompiledSort, SegmentSort, SortValue};
use std::cmp::Ordering;
use std::sync::Arc;
use tantivy::collector::{Collector, SegmentCollector};
use tantivy::query::Weight;
use tantivy::{SegmentOrdinal, SegmentReader};
use wagon_core::Result;

/// The ranked window a search returns.
#[derive(Debug)]
pub struct TopHits {
    /// Matching documents seen. Exact unless the deadline cut the search short.
    pub total: usize,
    pub hits: Vec<Candidate>,
    pub timed_out: bool,
}

/// Top-k by a list of [`SortKey`](wagon_core::search::SortKey)s.
///
/// A proper segment-parallel collector: one child per segment, each with its own
/// bounded buffer, merged at the end. Fast-field slots are resolved once when the
/// request is compiled and the segment's columns are opened once in `for_segment`.
///
/// # Paging
///
/// `from`/`size` is served by collecting `from + size` per segment and dropping the
/// first `from` after the merge — the window has to be cut globally, because a
/// segment does not know how many better documents other segments hold. Deep paging
/// that way costs `from + size` per segment; past a few pages, use a cursor
/// ([`crate::cursor`]), which collects only `size`.
pub struct TopHitsCollector {
    plan: Arc<SegmentSort>,
    env: Arc<EvalEnv>,
    from: usize,
    size: usize,
    after: Option<Arc<AfterPoint>>,
    deadline: Arc<Deadline>,
}

impl TopHitsCollector {
    /// Whether this collector needs to be shown documents.
    ///
    /// `size: 0` asks only how many documents matched: no hit is kept and no
    /// sort key is ever evaluated. A caller that can work the count out another
    /// way can then skip the walk entirely and hand the number over with
    /// [`TopHitsSegmentCollector::count_matches_unseen`].
    pub fn wants_hits(&self) -> bool {
        self.size > 0
    }

    pub fn new(
        sort: Arc<CompiledSort>,
        env: Arc<EvalEnv>,
        from: usize,
        size: usize,
        deadline: Arc<Deadline>,
    ) -> Result<Self> {
        let plan = Arc::new(SegmentSort::resolve(sort, &env)?);
        Ok(TopHitsCollector {
            plan,
            env,
            from,
            size,
            after: None,
            deadline,
        })
    }

    /// Resume after a cursor position. `from` is ignored once a cursor is in play:
    /// the cursor *is* the offset.
    pub fn after(mut self, after: Arc<AfterPoint>) -> Self {
        self.after = Some(after);
        self.from = 0;
        self
    }

    pub fn sort(&self) -> &Arc<CompiledSort> {
        self.plan.sort()
    }

    fn per_segment_limit(&self) -> usize {
        self.from.saturating_add(self.size)
    }

    /// Open a child against fast-field columns the caller already holds, so a search
    /// that also aggregates opens them once for the whole segment.
    pub(crate) fn open_segment(
        &self,
        ord: SegmentOrdinal,
        ff: Arc<SegmentFastFields>,
    ) -> TopHitsSegmentCollector {
        TopHitsSegmentCollector::open(
            self.plan.clone(),
            self.env.clone(),
            ff,
            ord,
            self.per_segment_limit(),
            self.after.clone(),
        )
    }
}

/// One segment's share of a top-k collection.
pub struct TopHitsSegmentCollector {
    plan: Arc<SegmentSort>,
    eval: SegmentEval,
    top: BoundedTop,
    after: Option<Arc<AfterPoint>>,
    segment: u32,
    total: usize,
    timed_out: bool,
    /// Scratch for the sort key, refilled per document. See `collect`.
    key_buf: Vec<SortValue>,
}

impl TopHitsSegmentCollector {
    pub(crate) fn open(
        plan: Arc<SegmentSort>,
        env: Arc<EvalEnv>,
        ff: Arc<SegmentFastFields>,
        segment: u32,
        limit: usize,
        after: Option<Arc<AfterPoint>>,
    ) -> Self {
        TopHitsSegmentCollector {
            top: BoundedTop::new(plan.sort().clone(), limit),
            eval: SegmentEval::new(env, ff),
            plan,
            after,
            segment,
            total: 0,
            timed_out: false,
            key_buf: Vec::new(),
        }
    }

    /// Record `n` matches without being shown them.
    ///
    /// Only for a caller that knows how many documents matched without walking
    /// them — a query matching every document over a segment with no deletes,
    /// where the answer is the segment's length. Safe only when no hit is
    /// wanted, since nothing here can keep a hit it was never shown; see
    /// [`TopHitsCollector::wants_hits`].
    pub fn count_matches_unseen(&mut self, n: usize) {
        self.total += n;
    }
}

impl TopHitsSegmentCollector {
    pub(crate) fn mark_timed_out(&mut self) {
        self.timed_out = true;
    }
}

impl SegmentCollector for TopHitsSegmentCollector {
    type Fruit = (usize, Vec<Candidate>, bool);

    fn collect(&mut self, doc: u32, score: f32) {
        // Counted before the cursor filter: `total` is how many documents match the
        // query, not how many are left on this page.
        self.total += 1;

        // With no cursor, text keys stay as segment-local ordinals and are resolved
        // at harvest for the few that survive. A cursor has to compare against text
        // the client sent, which did not come from this segment's dictionary, so
        // that path resolves as it goes.
        // `size: 0` -- an aggregation-only or count-only request -- admits nothing, so
        // building its sort key is pure waste. It was the single largest cost of a
        // terms aggregation: 50,000 keys built and dropped to return no hits at all.
        // A cursor still needs the key, because it decides what the page skips.
        if self.top.wants_nothing() && self.after.is_none() {
            return;
        }

        // Filled into a buffer this collector owns and reuses: a document that loses
        // to the current threshold is the common case and must not allocate.
        if self.after.is_some() {
            self.plan
                .key_into_buf(&mut self.key_buf, doc, score, &self.eval);
        } else {
            self.plan
                .segment_key_into(&mut self.key_buf, doc, score, &self.eval);
        }
        let key = &self.key_buf;
        let (top, eval, segment) = (&mut self.top, &self.eval, self.segment);

        if let Some(after) = &self.after {
            match self.plan.sort().compare(key, &after.sort) {
                // Ranks before the cursor: already returned on an earlier page.
                Ordering::Less => return,
                // A tie on the sort values alone; only the id can decide, and it is
                // worth resolving precisely because this is the boundary.
                Ordering::Equal => {
                    let Some(last) = after.id.as_deref() else {
                        return;
                    };
                    if eval.doc_id(doc).as_str() <= last {
                        return;
                    }
                    top.offer_ref_with(key, score, segment, doc, || eval.doc_id_ord(doc));
                    return;
                }
                Ordering::Greater => {}
            }
        }
        top.offer_ref_with(key, score, segment, doc, || eval.doc_id_ord(doc));
    }

    fn harvest(self) -> Self::Fruit {
        let mut hits = self.top.finish();
        // Ordinals are only meaningful inside the segment that produced them, and
        // the next thing that happens to these candidates is a merge across
        // segments. Resolve here, and only here -- for the survivors, not for every
        // document that matched.
        resolve_page(&self.plan, &mut hits, &self.eval);
        (self.total, hits, self.timed_out)
    }
}

impl Collector for TopHitsCollector {
    type Fruit = TopHits;
    type Child = TopHitsSegmentCollector;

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

    fn merge_fruits(&self, fruits: Vec<(usize, Vec<Candidate>, bool)>) -> tantivy::Result<TopHits> {
        let mut total = 0;
        let mut timed_out = false;
        let mut pool = Vec::new();
        for (segment_total, candidates, segment_timed_out) in fruits {
            total += segment_total;
            timed_out |= segment_timed_out;
            pool.extend(candidates);
        }
        Ok(TopHits {
            total,
            hits: rank(self.plan.sort(), pool, self.from, self.size),
            timed_out,
        })
    }
}

/// Put the text back on a page of survivors: sort keys first, then ids.
///
/// Column by column rather than document by document. Resolving an ordinal means
/// finding and decompressing the dictionary block that holds it, so a page resolved in
/// ranking order decompresses one block per result and revisits the same blocks over and
/// over -- which is what made `from=1000` spend most of its time in ZSTD. Resolved as a
/// batch, each block is opened once.
///
/// The per-document path stays as the fallback, and still runs for anything the batch
/// could not resolve, so this is a change of order and not of meaning.
pub(crate) fn resolve_page(plan: &SegmentSort, hits: &mut [Candidate], eval: &SegmentEval) {
    if hits.is_empty() {
        return;
    }
    let mut batch: Vec<(u64, usize)> = Vec::new();
    let mut text: Vec<String> = Vec::new();

    for (key, slot) in plan.keyed_slots() {
        batch.clear();
        batch.extend(
            hits.iter()
                .enumerate()
                .filter_map(|(i, c)| match c.sort.get(key) {
                    Some(SortValue::StrOrd(ord)) => Some((*ord, i)),
                    _ => None,
                }),
        );
        if batch.is_empty() {
            continue;
        }
        text.clear();
        text.resize(hits.len(), String::new());
        if eval
            .fast_fields()
            .resolve_term_ords(slot, &mut batch, &mut text)
        {
            for (i, c) in hits.iter_mut().enumerate() {
                if matches!(c.sort.get(key), Some(SortValue::StrOrd(_))) {
                    c.sort[key] = SortValue::Str(std::mem::take(&mut text[i]));
                }
            }
        }
    }

    // Whatever the batch left as an ordinal -- a column it could not read, a dictionary
    // missing an entry -- is resolved the original way, one document at a time.
    for c in hits.iter_mut() {
        plan.resolve_strings(&mut c.sort, c.doc, eval);
    }

    batch.clear();
    batch.extend(
        hits.iter()
            .enumerate()
            .filter_map(|(i, c)| c.id_ord.map(|ord| (ord, i))),
    );
    text.clear();
    text.resize(hits.len(), String::new());
    let batched = !batch.is_empty() && eval.resolve_doc_ids(&mut batch, &mut text);
    for (i, c) in hits.iter_mut().enumerate() {
        c.id = if batched {
            std::mem::take(&mut text[i])
        } else {
            eval.doc_id(c.doc)
        };
    }
}
