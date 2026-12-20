//! Nearest-neighbour search over a `dense_vector` field: two paths, one
//! answer shape.
//!
//! **The exhaustive scan.** Every document carrying the field is scored and
//! the best `k` kept, linear in the segment. It is correct by construction,
//! and it is the baseline the approximate path is measured against:
//! `docs/adr/0004-vector-search.md` says recall must be published next to
//! latency, and recall is meaningless without the exact answer to compare
//! with. This is that answer, and it is **deliberately still reachable** --
//! see [`KnnQuery::exhaustive_hits`], which the recall suite calls directly.
//!
//! **The HNSW graph.** A segment that has one, built when it was sealed (see
//! `kaus_index::vectors`), is walked instead. It is approximate, so it is
//! taken only when every condition that would make it answer a *different*
//! question is ruled out: the dimensions and the similarity must match what
//! the graph was built under, and enough of its nodes must still be alive to
//! fill `k` after the deleted ones are dropped. Anything else -- no graph, a
//! graph from a newer format, a file somebody truncated, a segment so
//! riddled with deletes that the over-fetch would cost more than the scan --
//! falls through to the scan. **A missing or broken graph is a slow answer,
//! never a wrong one and never an error.**
//!
//! The clause is a `Query`, so a `bool` can narrow what it ranks and a
//! `script_score` can wrap it and read the similarity through `score()`. That
//! is what lets a vector score meet a live counter in one expression.

use kaus_core::schema::Similarity;
use kaus_core::{KausError, Result};
use kaus_index::fastfields::SegmentFastFields;
use kaus_index::{FieldMap, VectorGraphs};
use std::sync::Arc;
use tantivy::query::{Explanation, Query as TQuery, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, SegmentReader, TantivyError, TERMINATED};

/// Candidate-list width used when a query does not name one.
///
/// From the table in `docs/vector-search.md`: over 50,000 clustered vectors
/// -- the shape a real embedding corpus has -- `ef=128` recalls 0.97 at 64
/// dimensions and 0.94 at 256, and is still 8x to 24x faster than the scan.
/// A lower default would buy latency nobody asked for at a recall the caller
/// cannot see they lost; a caller who wants that trade makes it explicitly
/// with `num_candidates`.
pub const DEFAULT_EF: usize = 128;

/// A `knn` clause, compiled.
#[derive(Clone)]
pub struct KnnQuery {
    fields: Arc<FieldMap>,
    /// The Kaus field name. Not cosmetic: it is half the key a graph is
    /// stored under, because one index may carry several vector fields and
    /// each gets a graph of its own.
    field: String,
    slot: usize,
    vector: Arc<Vec<f32>>,
    similarity: Similarity,
    k: usize,
    ef: usize,
    /// The graphs beside this index, when the reader that compiled this query
    /// had any. `None` is the scan, and so is every graph this one cannot
    /// use.
    graphs: Option<Arc<VectorGraphs>>,
}

impl KnnQuery {
    /// An exhaustive clause: no graph is consulted even where one exists.
    ///
    /// This is the oracle. The recall suite calls it to get the exact answer
    /// the approximate one is scored against, so it has to stay reachable
    /// from outside this module however the routing changes.
    pub fn new(
        fields: Arc<FieldMap>,
        slot: usize,
        vector: Vec<f32>,
        similarity: Similarity,
        k: usize,
    ) -> Self {
        KnnQuery {
            fields,
            field: String::new(),
            slot,
            vector: Arc::new(vector),
            similarity,
            k,
            ef: DEFAULT_EF,
            graphs: None,
        }
    }

    /// Route through the HNSW graph of any segment that has one for `field`,
    /// scanning the rest.
    pub fn with_graphs(
        mut self,
        field: &str,
        graphs: Option<Arc<VectorGraphs>>,
        num_candidates: Option<usize>,
    ) -> Self {
        self.field = field.to_string();
        self.graphs = graphs;
        // Clamped to `k` rather than refused: a candidate list narrower than
        // the answer cannot hold the answer, so a caller asking for one is
        // asking for something that does not exist rather than something
        // wrong.
        self.ef = num_candidates.unwrap_or(DEFAULT_EF).max(self.k);
        self
    }
}

impl std::fmt::Debug for KnnQuery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The vector itself is not printed: it is hundreds of numbers and
        // says nothing a reader of a debug line wants.
        write!(
            f,
            "Knn {{ field: {:?}, dims: {}, k: {}, ef: {}, similarity: {:?}, graphs: {} }}",
            self.field,
            self.vector.len(),
            self.k,
            self.ef,
            self.similarity,
            self.graphs.is_some()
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

impl KnnQuery {
    /// The exact answer: score every live document carrying the field, keep
    /// the best `k`.
    ///
    /// Public because it is the recall oracle. ADR 0004 requires the
    /// approximate path to be measured against brute force, and a baseline
    /// that can only be reached by deleting the graph is not a baseline.
    pub fn exhaustive_hits(
        &self,
        reader: &SegmentReader,
        boost: Score,
    ) -> tantivy::Result<Vec<(DocId, Score)>> {
        let ff = SegmentFastFields::open(&self.fields, reader)
            .map_err(|e| TantivyError::InvalidArgument(e.to_string()))?;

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
            // mapping said what it says now. The graph builder applies the
            // same rule, so both paths rank the same candidate set.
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
        Ok(hits)
    }

    /// The approximate answer, or `None` when this segment's graph cannot be
    /// trusted to give one.
    ///
    /// Every `None` here is a fall-through to [`KnnQuery::exhaustive_hits`],
    /// which is exact. That is the contract the whole feature rests on: the
    /// graph may be absent, stale in format, truncated or useless, and the
    /// worst that happens is a slower query.
    pub fn graph_hits(&self, reader: &SegmentReader, boost: Score) -> Option<Vec<(DocId, Score)>> {
        let graph = self.graphs.as_ref()?.get(reader, &self.field)?;

        // A graph outlives the mapping that produced it. If the mapping now
        // says 128 dimensions and the graph was built over 64, or the measure
        // changed from cosine to L2, the graph is navigable for a question
        // nobody asked. Scan instead; the next merge rebuilds it.
        if graph.dims() != self.vector.len() || graph.similarity() != self.similarity {
            tracing::debug!(
                field = %self.field,
                "an HNSW graph was built under a different mapping; scanning instead"
            );
            return None;
        }

        let alive = reader.alive_bitset();
        // An over-count: it includes documents that never carried a vector and
        // so were never nodes. That direction is the safe one.
        let deleted = reader.num_deleted_docs() as usize;
        let total = graph.len();
        let want = self.k.min(total);
        let fetch = fetch_width(want, total, deleted);

        // Where the fetch would walk more than half the graph, the scan is
        // both cheaper and exact: this is the segment that has been deleted
        // into uselessness, and it is also what stops a pathological `k` from
        // turning a graph walk into a slow full traversal.
        if fetch * 2 > total {
            return None;
        }

        let mut hits: Vec<(DocId, Score)> = graph
            .search(&self.vector, fetch, self.ef.max(fetch))
            .into_iter()
            .filter(|(doc, _)| alive.is_none_or(|a| a.is_alive(*doc)))
            .take(self.k)
            .map(|(doc, score)| (doc, score * boost))
            .collect();

        // The one case the estimate above cannot cover: deletes that are not
        // spread through the corpus but concentrated in exactly this query's
        // neighbourhood, so the whole candidate list comes back dead however
        // wide it is. No width survives that, only noticing it.
        if hits.len() < want {
            return None;
        }

        hits.sort_unstable_by_key(|(doc, _)| *doc);
        Some(hits)
    }
}

/// How many neighbours to ask the graph for, so that `want` of them survive
/// the alive filter.
///
/// The first version of this was `want + deleted`, on the reasoning that
/// every deleted document might be in the answer. It is correct and it is
/// ruinous: a segment with a thousand deletes made every `knn` a
/// thousand-wide search, and the measured latency went from 279 µs to
/// 1,773 µs for a graph that had lost 5% of its documents.
///
/// Deleted documents are not concentrated in anyone's top `k`; they are
/// spread through the corpus like any other subset. So ask for the expected
/// number, plus three standard deviations of the binomial that governs how
/// many come back dead. Three sigma makes coming up short rare rather than
/// routine, and when it does happen the caller falls through to the exact
/// answer -- so being wrong costs latency on one query, never a neighbour.
fn fetch_width(want: usize, total: usize, deleted: usize) -> usize {
    if deleted == 0 {
        return want;
    }
    let live = total.saturating_sub(deleted).max(1);
    let expected = want.saturating_mul(total).div_ceil(live);
    (expected + 3 * expected.isqrt() + 4).min(total)
}

impl Weight for KnnQuery {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let hits = match self.graph_hits(reader, boost) {
            Some(hits) => hits,
            None => self.exhaustive_hits(reader, boost)?,
        };
        Ok(Box::new(KnnScorer { hits, at: 0 }))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        // The path is decided here rather than by asking the scorer twice:
        // `graph_hits` is a whole graph search, and an explanation that ran
        // one to produce the hits and a second to find out which path had
        // produced them would cost double for an answer it already had.
        let graph = self.graph_hits(reader, 1.0);
        let measure = match self.similarity {
            Similarity::Cosine => "cosine similarity",
            Similarity::DotProduct => "dot product",
            Similarity::L2 => "l2 distance as a score",
        };
        // Which path answered is the first thing anyone debugging a missing
        // neighbour needs, and it is invisible from the outside: the two
        // return the same shape and usually the same documents. An
        // explanation that says "exhaustive" whatever ran is worse than none.
        let how = match &graph {
            Some(_) => format!("{measure}, HNSW graph at ef={}", self.ef),
            None => format!("{measure}, exhaustive"),
        };
        let hits = match graph {
            Some(hits) => hits,
            None => self.exhaustive_hits(reader, 1.0)?,
        };
        match hits.iter().find(|(d, _)| *d == doc) {
            Some((_, score)) => Ok(Explanation::new_with_string(how, *score)),
            None => Err(TantivyError::InvalidArgument(format!(
                "document {doc} is not among the {} nearest",
                self.k
            ))),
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

#[cfg(test)]
mod fetch_tests {
    use super::fetch_width;

    /// The property the measured regression was about: the width tracks the
    /// *proportion* of the segment that is dead, not the count. A thousand
    /// deletes out of fifty thousand is a 5% loss and must cost a handful of
    /// extra candidates, not a thousand of them.
    #[test]
    fn the_width_tracks_the_delete_proportion_and_not_the_delete_count() {
        assert_eq!(
            fetch_width(10, 50_000, 0),
            10,
            "nothing dead, nothing extra"
        );

        let five_percent = fetch_width(10, 50_000, 2_500);
        assert!(
            five_percent < 30,
            "5% deleted asked for {five_percent} candidates for 10 neighbours"
        );

        // Ten times the deletes at ten times the corpus is the same
        // proportion, so it must be the same width. `want + deleted` fails
        // this on the second argument alone.
        assert_eq!(five_percent, fetch_width(10, 500_000, 25_000));

        // And the width does rise with the proportion, or it would not be
        // covering anything.
        assert!(fetch_width(10, 50_000, 25_000) > five_percent);
    }

    /// Enough, with room to spare, for the binomial it is covering. Checked
    /// by simulation rather than by trusting the algebra: `3 sigma` is only
    /// the right answer if the sigma is right.
    #[test]
    fn the_width_fills_k_on_all_but_a_handful_of_draws() {
        let (total, deleted, want) = (50_000usize, 20_000usize, 10usize);
        let fetch = fetch_width(want, total, deleted);
        let p_dead = deleted as f64 / total as f64;

        // A deterministic sweep of the dead/alive patterns rather than an
        // RNG: the test must fail for the same reason every time it fails.
        let mut short = 0;
        let trials = 2_000;
        let mut state = 0x243F_6A88_85A3_08D3u64;
        for _ in 0..trials {
            let mut alive = 0;
            for _ in 0..fetch {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let u = (state >> 11) as f64 / (1u64 << 53) as f64;
                if u >= p_dead {
                    alive += 1;
                }
            }
            if alive < want {
                short += 1;
            }
        }
        assert!(
            short * 100 < trials,
            "the fetch of {fetch} came up short on {short} of {trials} draws"
        );
    }
}
