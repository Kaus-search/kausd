//! A collected document, and the bounded buffer that keeps the best few.

use crate::sort::{CompiledSort, SortValue};
use std::cmp::Ordering;
use std::sync::Arc;
use wagon_core::search::Hit;

/// One document that survived collection, with everything needed to rank it against
/// documents from any other segment.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub sort: Vec<SortValue>,
    /// The Wagon document id, and the final sort tie-break.
    ///
    /// Empty while the candidate is still inside the segment that produced it: the
    /// tie-break uses [`Candidate::id_ord`] there, and the text is resolved at
    /// harvest for the few documents that survive. Resolving it during collection
    /// is an sstable dictionary lookup per *matching* document — profiling put 86%
    /// of a scored query's time in exactly that call.
    pub id: String,
    /// The id's segment-local term ordinal. Only comparable within `segment`.
    pub id_ord: Option<u64>,
    pub score: f32,
    pub segment: u32,
    pub doc: u32,
}

impl Candidate {
    pub fn key(&self) -> (&[SortValue], &str) {
        (&self.sort, &self.id)
    }

    pub fn into_hit(self) -> Hit {
        Hit {
            id: self.id,
            score: self.score,
            source: None,
            sort_values: self.sort.iter().map(SortValue::to_value).collect(),
            inner_hits: Vec::new(),
            highlight: Default::default(),
        }
    }
}

/// Keeps the best `k` candidates under a [`CompiledSort`].
///
/// Buffers up to `2k` and prunes in one sort, which is linear amortised and, more
/// usefully here, lets the sort comparator stay a closure over the request's keys
/// instead of an `Ord` impl the type cannot have.
pub struct BoundedTop {
    sort: Arc<CompiledSort>,
    k: usize,
    buf: Vec<Candidate>,
    /// Sort values of the current k-th best, once there is one. A candidate worse
    /// than this on sort values alone is rejected before its document id is
    /// resolved, which is the expensive part of admitting one.
    threshold: Option<Vec<SortValue>>,
}

impl BoundedTop {
    pub fn new(sort: Arc<CompiledSort>, k: usize) -> Self {
        BoundedTop {
            sort,
            k,
            buf: Vec::new(),
            threshold: None,
        }
    }

    /// Whether this buffer can admit anything at all.
    ///
    /// `size: 0` asks for no hits -- an aggregation-only or count-only request. The
    /// sort key for such a request is built and immediately discarded, so a caller
    /// that checks this first can skip building it.
    #[inline]
    pub fn wants_nothing(&self) -> bool {
        self.k == 0
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Offer a document. `id_ord` is the id's segment-local term ordinal, used as
    /// the tie-break; the id text is resolved later, by the collector's harvest.
    pub fn offer(
        &mut self,
        sort: Vec<SortValue>,
        score: f32,
        segment: u32,
        doc: u32,
        id_ord: Option<u64>,
    ) {
        if !self.admits(&sort) {
            return;
        }
        self.push(sort, score, segment, doc, id_ord);
    }

    /// Offer a key the caller owns and will reuse.
    ///
    /// Collection runs once per *matching* document but admits only the few that beat
    /// the current threshold. Testing the threshold against a borrowed key means a
    /// rejected document -- nearly all of them, once the top-k is warm -- costs no
    /// allocation at all; only an admitted key is copied.
    pub fn offer_ref(
        &mut self,
        sort: &[SortValue],
        score: f32,
        segment: u32,
        doc: u32,
        id_ord: Option<u64>,
    ) {
        self.offer_ref_with(sort, score, segment, doc, || id_ord);
    }

    /// As [`CandidateSet::offer_ref`], but the tie-break ordinal is only read
    /// if the document is going to be kept.
    ///
    /// The ordinal costs a fast-field lookup, and on a deep page almost every
    /// document loses: a heap of a thousand fed fifty thousand documents threw
    /// away forty-nine thousand of these before this existed. The closure is
    /// not laziness for its own sake -- it is the difference between paying
    /// per match and paying per survivor.
    pub fn offer_ref_with(
        &mut self,
        sort: &[SortValue],
        score: f32,
        segment: u32,
        doc: u32,
        id_ord: impl FnOnce() -> Option<u64>,
    ) {
        if !self.admits(sort) {
            return;
        }
        self.push(sort.to_vec(), score, segment, doc, id_ord());
    }

    /// Whether this key could still make the top `k`.
    #[inline]
    fn admits(&self, sort: &[SortValue]) -> bool {
        if self.k == 0 {
            return false;
        }
        match &self.threshold {
            // Only a strict loss on the sort values can be decided without the
            // tie-break; an exact tie is admitted and settled during the prune.
            Some(threshold) => self.sort.compare(sort, threshold) != Ordering::Greater,
            None => true,
        }
    }

    fn push(
        &mut self,
        sort: Vec<SortValue>,
        score: f32,
        segment: u32,
        doc: u32,
        id_ord: Option<u64>,
    ) {
        self.buf.push(Candidate {
            sort,
            id: String::new(),
            id_ord,
            score,
            segment,
            doc,
        });
        if self.buf.len() >= self.k.saturating_mul(2).max(self.k + 1) {
            self.prune();
        }
    }

    /// Order two candidates of the same segment: sort values, then id ordinal.
    ///
    /// Sound only within one segment, which is where `BoundedTop` lives. Ordinals
    /// from two segments name terms in two different dictionaries; the cross-segment
    /// order is settled by [`crate::candidate::rank`], after harvest has put the
    /// text back.
    fn compare_in_segment(sort: &CompiledSort, a: &Candidate, b: &Candidate) -> Ordering {
        sort.compare(&a.sort, &b.sort)
            .then_with(|| a.id_ord.cmp(&b.id_ord))
    }

    fn prune(&mut self) {
        let sort = self.sort.clone();
        self.buf
            .sort_by(|a, b| Self::compare_in_segment(&sort, a, b));
        self.buf.truncate(self.k);
        if self.buf.len() == self.k {
            self.threshold = self.buf.last().map(|c| c.sort.clone());
        }
    }

    /// The best `k`, in order.
    pub fn finish(mut self) -> Vec<Candidate> {
        let sort = self.sort.clone();
        self.buf
            .sort_by(|a, b| Self::compare_in_segment(&sort, a, b));
        self.buf.truncate(self.k);
        self.buf
    }
}

/// Order a pool of candidates from any number of segments and take one window.
pub fn rank(
    sort: &CompiledSort,
    mut pool: Vec<Candidate>,
    from: usize,
    size: usize,
) -> Vec<Candidate> {
    pool.sort_by(|a, b| sort.compare_full(a.key(), b.key()));
    if from >= pool.len() {
        return Vec::new();
    }
    pool.drain(..from);
    pool.truncate(size);
    pool
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sort::SortKeySpec;

    fn sort_desc() -> Arc<CompiledSort> {
        Arc::new(CompiledSort::from_specs(vec![SortKeySpec::field(
            "n", true, false,
        )]))
    }

    fn cand(n: f64, id: &str) -> Candidate {
        Candidate {
            sort: vec![SortValue::Num(n)],
            id: id.to_string(),
            // A merged candidate: its text is already resolved, so the ordinal is
            // spent and `rank` compares the ids themselves.
            id_ord: None,
            score: n as f32,
            segment: 0,
            doc: 0,
        }
    }

    #[test]
    fn bounded_top_keeps_the_best_k_whatever_the_arrival_order() {
        let sort = sort_desc();
        for seed in 0..7u64 {
            let mut top = BoundedTop::new(sort.clone(), 3);
            let mut order: Vec<u64> = (0..50).collect();
            // A cheap deterministic shuffle: arrival order must not matter.
            order.sort_by_key(|v| (v * 37 + seed * 11) % 50);
            for v in order {
                // Ids `d00..d49` sort the same way their ordinals do, which is the
                // property the segment-local tie-break relies on.
                top.offer(
                    vec![SortValue::Num(v as f64)],
                    v as f32,
                    0,
                    v as u32,
                    Some(v),
                );
            }
            let got: Vec<u32> = top.finish().into_iter().map(|c| c.doc).collect();
            assert_eq!(got, vec![49, 48, 47], "seed {seed}");
        }
    }

    #[test]
    fn exact_ties_are_resolved_by_id_ordinal_not_by_arrival() {
        // Inside a segment the id's term ordinal stands in for the id: the
        // dictionary is sorted, so ordinal order is id order. The ids below are
        // offered out of order with the ordinals their text would have.
        let sort = sort_desc();
        let mut top = BoundedTop::new(sort, 2);
        for (doc, (_id, ord)) in [("zz", 3u64), ("aa", 0), ("mm", 2), ("bb", 1)]
            .into_iter()
            .enumerate()
        {
            top.offer(vec![SortValue::Num(1.0)], 1.0, 0, doc as u32, Some(ord));
        }
        let got: Vec<Option<u64>> = top.finish().into_iter().map(|c| c.id_ord).collect();
        assert_eq!(
            got,
            vec![Some(0), Some(1)],
            "the two lowest ids win the tie"
        );
    }

    #[test]
    fn a_document_with_no_id_sorts_before_every_real_one() {
        let sort = sort_desc();
        let mut top = BoundedTop::new(sort, 2);
        top.offer(vec![SortValue::Num(1.0)], 1.0, 0, 0, Some(5));
        top.offer(vec![SortValue::Num(1.0)], 1.0, 0, 1, None);
        let got: Vec<Option<u64>> = top.finish().into_iter().map(|c| c.id_ord).collect();
        assert_eq!(got, vec![None, Some(5)]);
    }

    #[test]
    fn rank_takes_the_requested_window() {
        let sort = sort_desc();
        let pool = vec![cand(1.0, "a"), cand(3.0, "c"), cand(2.0, "b")];
        let window = rank(&sort, pool.clone(), 1, 1);
        assert_eq!(window.len(), 1);
        assert_eq!(window[0].id, "b");
        assert!(rank(&sort, pool, 9, 5).is_empty());
    }

    #[test]
    fn size_zero_collects_nothing() {
        let mut top = BoundedTop::new(sort_desc(), 0);
        top.offer(vec![SortValue::Num(1.0)], 1.0, 0, 0, Some(0));
        assert!(top.is_empty());
    }
}
