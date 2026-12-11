//! A collected document, and the bounded buffer that keeps the best few.

use crate::sort::{CompiledSort, SortValue};
use kaus_core::search::Hit;
use std::cmp::Ordering;
use std::sync::Arc;

/// One document that survived collection, with everything needed to rank it against
/// documents from any other segment.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub sort: Vec<SortValue>,
    /// The Kaus document id. Also the final sort tie-break, which is why it is
    /// resolved during collection rather than at the end.
    pub id: String,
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

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Offer a document. `resolve_id` is only called when the document might make
    /// the cut.
    pub fn offer(
        &mut self,
        sort: Vec<SortValue>,
        score: f32,
        segment: u32,
        doc: u32,
        resolve_id: impl FnOnce() -> String,
    ) {
        if self.k == 0 {
            return;
        }
        if let Some(threshold) = &self.threshold {
            // Only a strict loss on the sort values can be decided without the id;
            // an exact tie has to be resolved by id, so it is admitted and pruned.
            if self.sort.compare(&sort, threshold) == Ordering::Greater {
                return;
            }
        }
        self.buf.push(Candidate {
            sort,
            id: resolve_id(),
            score,
            segment,
            doc,
        });
        if self.buf.len() >= self.k.saturating_mul(2).max(self.k + 1) {
            self.prune();
        }
    }

    fn prune(&mut self) {
        let sort = self.sort.clone();
        self.buf.sort_by(|a, b| sort.compare_full(a.key(), b.key()));
        self.buf.truncate(self.k);
        if self.buf.len() == self.k {
            self.threshold = self.buf.last().map(|c| c.sort.clone());
        }
    }

    /// The best `k`, in order.
    pub fn finish(mut self) -> Vec<Candidate> {
        let sort = self.sort.clone();
        self.buf.sort_by(|a, b| sort.compare_full(a.key(), b.key()));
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
                let id = format!("d{v:02}");
                top.offer(
                    vec![SortValue::Num(v as f64)],
                    v as f32,
                    0,
                    v as u32,
                    || id.clone(),
                );
            }
            let got: Vec<String> = top.finish().into_iter().map(|c| c.id).collect();
            assert_eq!(got, vec!["d49", "d48", "d47"], "seed {seed}");
        }
    }

    #[test]
    fn exact_ties_are_resolved_by_id_not_by_arrival() {
        let sort = sort_desc();
        let mut top = BoundedTop::new(sort, 2);
        for id in ["zz", "aa", "mm", "bb"] {
            let owned = id.to_string();
            top.offer(vec![SortValue::Num(1.0)], 1.0, 0, 0, || owned.clone());
        }
        let got: Vec<String> = top.finish().into_iter().map(|c| c.id).collect();
        assert_eq!(got, vec!["aa", "bb"]);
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
        top.offer(vec![SortValue::Num(1.0)], 1.0, 0, 0, || "a".into());
        assert!(top.is_empty());
    }
}
