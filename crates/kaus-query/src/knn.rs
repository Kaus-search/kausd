//! Nearest-neighbour search over a `dense_vector` field.
//!
//! **Exhaustive, not approximate.** Every document carrying the field is
//! scored and the best `k` kept. That is linear in the segment, and it is the
//! right thing to build first for two reasons: it is correct by construction,
//! so the query, scoring and composition work can be trusted while it is the
//! only implementation; and it is the baseline an approximate index has to be
//! measured against. `docs/adr/0004-vector-search.md` says recall must be
//! published next to latency, and recall is meaningless without the exact
//! answer to compare with. This is that answer.
//!
//! The clause is a `Query`, so a `bool` can narrow what it ranks and a
//! `script_score` can wrap it and read the similarity through `score()`. That
//! is what lets a vector score meet a live counter in one expression.

use kaus_core::schema::Similarity;
use kaus_core::{KausError, Result};
use kaus_index::fastfields::SegmentFastFields;
use kaus_index::FieldMap;
use std::sync::Arc;
use tantivy::query::{Explanation, Query as TQuery, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, SegmentReader, TantivyError, TERMINATED};

/// A `knn` clause, compiled.
#[derive(Clone)]
pub struct KnnQuery {
    fields: Arc<FieldMap>,
    slot: usize,
    vector: Arc<Vec<f32>>,
    similarity: Similarity,
    k: usize,
}

impl KnnQuery {
    pub fn new(
        fields: Arc<FieldMap>,
        slot: usize,
        vector: Vec<f32>,
        similarity: Similarity,
        k: usize,
    ) -> Self {
        KnnQuery {
            fields,
            slot,
            vector: Arc::new(vector),
            similarity,
            k,
        }
    }
}

impl std::fmt::Debug for KnnQuery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The vector itself is not printed: it is hundreds of numbers and
        // says nothing a reader of a debug line wants.
        write!(
            f,
            "Knn {{ dims: {}, k: {}, similarity: {:?} }}",
            self.vector.len(),
            self.k,
            self.similarity
        )
    }
}

impl TQuery for KnnQuery {
    fn weight(
        &self,
        _scoring: tantivy::query::EnableScoring<'_>,
    ) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(self.clone()))
    }
}

impl Weight for KnnQuery {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let ff = SegmentFastFields::open(&self.fields, reader)
            .map_err(|e| TantivyError::InvalidArgument(e.to_string()))?;

        // Score every document that carries the field, keep the best k.
        //
        // A bounded heap rather than a sort of everything: the segment may
        // hold millions of documents and k is usually tens, so holding all of
        // them to throw almost all away is the one avoidable cost here.
        let mut best: std::collections::BinaryHeap<Worst> = std::collections::BinaryHeap::new();
        let max_doc = reader.max_doc();
        let alive = reader.alive_bitset();
        let mut buf: Vec<f32> = Vec::with_capacity(self.vector.len());

        for doc in 0..max_doc {
            if let Some(alive) = alive {
                if !alive.is_alive(doc) {
                    continue;
                }
            }
            buf.clear();
            ff.for_each_f64(self.slot, doc, |v| buf.push(v as f32));
            // A document whose vector is the wrong length is skipped rather
            // than scored against part of itself. The schema refuses these on
            // the way in, so reaching here means an index written before the
            // mapping said what it says now.
            if buf.len() != self.vector.len() {
                continue;
            }
            let score = self.similarity.score(&self.vector, &buf) * boost;
            if best.len() < self.k {
                best.push(Worst(score, doc));
            } else if let Some(Worst(worst, _)) = best.peek() {
                if score > *worst {
                    best.pop();
                    best.push(Worst(score, doc));
                }
            }
        }

        // The heap gives worst-first; a DocSet must walk in document order.
        let mut hits: Vec<(DocId, Score)> = best.into_iter().map(|Worst(s, d)| (d, s)).collect();
        hits.sort_unstable_by_key(|(d, _)| *d);
        Ok(Box::new(KnnScorer { hits, at: 0 }))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.scorer(reader, 1.0)?;
        let mut found = scorer.doc();
        while found != TERMINATED && found < doc {
            found = scorer.advance();
        }
        if found == doc {
            let score = scorer.score();
            Ok(Explanation::new(
                match self.similarity {
                    Similarity::Cosine => "cosine similarity, exhaustive",
                    Similarity::DotProduct => "dot product, exhaustive",
                    Similarity::L2 => "l2 distance as a score, exhaustive",
                },
                score,
            ))
        } else {
            Err(TantivyError::InvalidArgument(format!(
                "document {doc} is not among the {} nearest",
                self.k
            )))
        }
    }

    fn count(&self, reader: &SegmentReader) -> tantivy::Result<u32> {
        // Not the number of documents carrying the field: the clause matches
        // at most k, so counting it any other way would disagree with what a
        // search returns.
        let mut scorer = self.scorer(reader, 1.0)?;
        let mut n = 0;
        while scorer.doc() != TERMINATED {
            n += 1;
            scorer.advance();
        }
        Ok(n)
    }
}

/// Ordered so that `BinaryHeap` -- a max-heap -- yields the *worst* score, which
/// is the one a better candidate should displace.
#[derive(PartialEq)]
struct Worst(Score, DocId);

impl Eq for Worst {}

impl Ord for Worst {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Reversed on score. NaN cannot arise -- `Similarity::score` returns
        // zero rather than NaN for a zero vector -- but `total_cmp` is used
        // anyway so that a future similarity cannot make this panic.
        other
            .0
            .total_cmp(&self.0)
            .then_with(|| other.1.cmp(&self.1))
    }
}

impl PartialOrd for Worst {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Walks the chosen neighbours in document order.
struct KnnScorer {
    hits: Vec<(DocId, Score)>,
    at: usize,
}

impl DocSet for KnnScorer {
    fn advance(&mut self) -> DocId {
        self.at += 1;
        self.doc()
    }

    fn doc(&self) -> DocId {
        self.hits.get(self.at).map_or(TERMINATED, |(d, _)| *d)
    }

    fn size_hint(&self) -> u32 {
        self.hits.len() as u32
    }
}

impl Scorer for KnnScorer {
    fn score(&mut self) -> Score {
        self.hits.get(self.at).map_or(0.0, |(_, s)| *s)
    }
}

/// Read a query vector, refusing anything that would make the distance a lie.
pub fn query_vector(field: &str, values: &[f32], dims: usize) -> Result<Vec<f32>> {
    if values.len() != dims {
        return Err(KausError::Query(format!(
            "field {field:?} holds {dims}-dimension vectors and the query gave \
             {}. A similarity between vectors of different lengths is a different \
             question, not a weaker answer",
            values.len()
        )));
    }
    if let Some(i) = values.iter().position(|v| !v.is_finite()) {
        return Err(KausError::Query(format!(
            "the query vector for {field:?} has a non-finite value at position {i}"
        )));
    }
    Ok(values.to_vec())
}
