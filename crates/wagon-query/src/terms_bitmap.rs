//! A `terms` filter backed by a Roaring bitmap, for value lists too long to
//! express as a boolean query.
//!
//! # Why a threshold
//!
//! A `terms` query with a handful of values is best served by Tantivy's own
//! [`TermSetQuery`](tantivy::query::TermSetQuery): it builds one FST automaton
//! over the sorted values and streams the term dictionary once, which is cheap
//! and keeps BM25 statistics available.
//!
//! That shape stops paying off once the list gets long: the per-clause bookkeeping
//! and the union scorer's heap both grow with the number of values, while the
//! answer the caller actually wants is a *set membership test* — these ids, this
//! tenant, this allow-list. Past [`TERMS_BITMAP_THRESHOLD`] values, Wagon instead
//! resolves every posting list once per segment into a [`RoaringBitmap`] and
//! iterates that. The union is then done by the bitmap (dense ranges collapse to
//! run containers, so 100 000 contiguous ids cost bytes, not a scorer each), the
//! result is naturally deduplicated and sorted, and iteration is a flat scan with
//! no heap.
//!
//! The threshold is **128**, chosen because that is roughly where the union
//! scorer's per-clause cost starts to dominate the cost of simply reading the
//! posting lists, and because a list that long is, in practice, always a filter
//! rather than a ranking signal. Scores are constant for exactly that reason: a
//! membership test has no meaningful IDF.

use std::sync::Arc;

use roaring::RoaringBitmap;
use tantivy::index::SegmentReader;
use tantivy::query::{ConstScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::schema::{Field, IndexRecordOption, Term};
use tantivy::{DocId, DocSet, Score, TantivyError, TERMINATED};

/// Number of values at which a `terms` query switches from a boolean of term
/// queries to a Roaring bitmap filter. See the module docs for the reasoning.
pub const TERMS_BITMAP_THRESHOLD: usize = 128;

/// Constant-score membership test over a large list of terms on one field.
#[derive(Debug, Clone)]
pub struct TermsBitmapQuery {
    field: Field,
    terms: Arc<Vec<Term>>,
}

impl TermsBitmapQuery {
    /// `terms` must all belong to `field`.
    pub fn new(field: Field, mut terms: Vec<Term>) -> TermsBitmapQuery {
        terms.sort_unstable();
        terms.dedup();
        TermsBitmapQuery {
            field,
            terms: Arc::new(terms),
        }
    }

    pub fn field(&self) -> Field {
        self.field
    }

    pub fn num_terms(&self) -> usize {
        self.terms.len()
    }
}

impl Query for TermsBitmapQuery {
    fn weight(&self, _enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(TermsBitmapWeight {
            field: self.field,
            terms: self.terms.clone(),
        }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        for term in self.terms.iter() {
            visitor(term, false);
        }
    }
}

struct TermsBitmapWeight {
    field: Field,
    terms: Arc<Vec<Term>>,
}

impl TermsBitmapWeight {
    /// One pass over the posting lists of this segment. Called once per segment,
    /// never per document.
    fn bitmap(&self, reader: &SegmentReader) -> tantivy::Result<RoaringBitmap> {
        let inverted = reader.inverted_index(self.field)?;
        let mut bitmap = RoaringBitmap::new();
        for term in self.terms.iter() {
            let Some(mut postings) = inverted.read_postings(term, IndexRecordOption::Basic)? else {
                continue;
            };
            let mut doc = postings.doc();
            while doc != TERMINATED {
                bitmap.insert(doc);
                doc = postings.advance();
            }
        }
        Ok(bitmap)
    }
}

impl Weight for TermsBitmapWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let bitmap = self.bitmap(reader)?;
        Ok(Box::new(ConstScorer::new(BitmapDocSet::new(bitmap), boost)))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        if !self.bitmap(reader)?.contains(doc) {
            return Err(TantivyError::InvalidArgument(format!(
                "Document #{doc} does not match the terms filter"
            )));
        }
        Ok(Explanation::new(
            "TermsBitmapQuery (constant score membership)",
            1.0,
        ))
    }

    fn count(&self, reader: &SegmentReader) -> tantivy::Result<u32> {
        let bitmap = self.bitmap(reader)?;
        let Some(alive) = reader.alive_bitset() else {
            return Ok(bitmap.len() as u32);
        };
        // `RoaringBitmap` has no in-place `retain`; counting the survivors is
        // cheaper than building a second bitmap just to measure it.
        Ok(bitmap.iter().filter(|doc| alive.is_alive(*doc)).count() as u32)
    }
}

/// A `DocSet` over a Roaring bitmap of document ids.
struct BitmapDocSet {
    iter: roaring::bitmap::IntoIter,
    len: u64,
    doc: DocId,
}

impl BitmapDocSet {
    fn new(bitmap: RoaringBitmap) -> BitmapDocSet {
        let len = bitmap.len();
        let mut iter = bitmap.into_iter();
        let doc = iter.next().unwrap_or(TERMINATED);
        BitmapDocSet { iter, len, doc }
    }
}

impl DocSet for BitmapDocSet {
    fn advance(&mut self) -> DocId {
        self.doc = self.iter.next().unwrap_or(TERMINATED);
        self.doc
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc >= target {
            return self.doc;
        }
        self.iter.advance_to(target);
        self.doc = self.iter.next().unwrap_or(TERMINATED);
        self.doc
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.len.min(u32::MAX as u64) as u32
    }
}
