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
//! `wagon_index::vectors`), is walked instead. It is approximate, so it is
//! taken only when every condition that would make it answer a *different*
//! question is ruled out: the dimensions and the similarity must match what
//! the graph was built under, and enough of its nodes must still be alive to
//! fill `k` after the deleted ones are dropped. Anything else -- no graph, a
//! graph from a newer format, a file somebody truncated, a segment so
//! riddled with deletes that the over-fetch would cost more than the scan --
//! falls through to the scan. **A missing or broken graph is a slow answer,
//! never a wrong one and never an error.**
//!
//! **And the graph holds `i8`, so it chooses candidates rather than scores
//! them.** What it hands back is over-fetched and rescored against the
//! full-precision vectors the fast field already holds -- see
//! `KnnQuery::rescored`. A score a caller sees, and a score a
//! `script_score` multiplies a counter by, is therefore the exact
//! similarity on every path, quantised graph included.
//!
//! The clause is a `Query`, so a `bool` can narrow what it ranks and a
//! `script_score` can wrap it and read the similarity through `score()`. That
//! is what lets a vector score meet a live counter in one expression.

use std::sync::Arc;
use tantivy::query::{Explanation, Query as TQuery, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, SegmentReader, TantivyError, TERMINATED};
use wagon_core::schema::Similarity;
use wagon_core::{Result, WagonError};
use wagon_index::fastfields::SegmentFastFields;
use wagon_index::{FieldMap, VectorGraphs};

/// Candidate-list width used when a query does not name one.
///
/// From the table in `docs/vector-search.md`: over 50,000 clustered vectors
/// -- the shape a real embedding corpus has -- `ef=128` recalls 0.967 at 64
/// dimensions, 0.934 at 256 and 0.945 at 768, and is still 6x to 26x faster
/// than the scan. A lower default would buy latency nobody asked for at a
/// recall the caller cannot see they lost; a caller who wants that trade
/// makes it explicitly with `num_candidates`.
pub const DEFAULT_EF: usize = 128;

/// Candidates fetched from the graph per neighbour wanted, before rescoring
/// against the full-precision fast field.
///
/// The graph holds `i8` (see `wagon_index::hnsw::quantise`), so the order it
/// returns is an order in a slightly distorted space. Over-fetching and
/// rescoring the candidates against the `f32` vectors the fast field
/// already holds puts the true order back over whatever the walk reached.
///
/// **Three, from two measurements that disagree about how much it matters
/// and agree about the price.**
///
/// On 50,000 vectors at ef=128 it buys almost nothing: against the `f32`
/// exhaustive oracle, `3x` and `10x` recovered 0.000 to 0.001 more
/// recall@10 than `1x`, because what quantisation costs there is
/// overwhelmingly candidates the walk never visited, and no over-fetch from
/// the same walk can find those. `ef` is the knob for that, not this.
///
/// On a 1,200-node graph with the same ef=128 -- a tenth of the graph in
/// the candidate list -- it buys a neighbour: at `1x` the clause stopped
/// agreeing exactly with the exhaustive scan on one query in twenty, and at
/// `3x` it agrees on all of them. That is a real misranking at the boundary
/// of the top `k`, and it is the shape a small segment has.
///
/// The price is the same either way and it is small: the graph's search
/// already carries an `ef`-wide candidate list and returns the best of it,
/// so asking for `3k` costs **no extra graph traversal at all** while
/// `3k <= ef` -- only `2k` more fast-field reads, measured at 3% of the
/// query. `10x` costs 12% and was worth nothing on any corpus tried, which
/// is where this stops.
///
/// Rescoring at all is worth its microseconds for a second reason the
/// multiplier does not touch: a segment returns its own top `k` and the
/// collector merges several segments' lists **by score**, so a quantised
/// score is not a cosmetic imprecision -- it is the number a cross-segment
/// merge is decided on, and the number a `script_score` multiplies a live
/// counter by.
///
/// The tables are in `docs/vector-search.md`.
pub const DEFAULT_RESCORE: usize = 3;

/// A `knn` clause, compiled.
#[derive(Clone)]
pub struct KnnQuery {
    fields: Arc<FieldMap>,
    /// The Wagon field name. Not cosmetic: it is half the key a graph is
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
    /// Over-fetch multiplier for the rescoring pass, or `None` to take the
    /// graph's own order and its quantised scores.
    ///
    /// `None` exists for the measurement: `docs/vector-search.md` publishes
    /// recall with and without rescoring, and a knob that cannot be turned
    /// off cannot be shown to be worth having.
    rescore: Option<usize>,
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
            rescore: Some(DEFAULT_RESCORE),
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

    /// Set, or switch off, the full-precision rescoring pass.
    pub fn with_rescore(mut self, rescore: Option<usize>) -> Self {
        self.rescore = rescore.map(|m| m.max(1));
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
        let fetch = fetch_plan(want, total, deleted, self.rescore)?;

        let candidates: Vec<(DocId, Score)> = graph
            .search(&self.vector, fetch, self.ef.max(fetch))
            .into_iter()
            .filter(|(doc, _)| alive.is_none_or(|a| a.is_alive(*doc)))
            .collect();

        let mut hits = match self.rescore {
            None => candidates
                .into_iter()
                .take(self.k)
                .map(|(doc, score)| (doc, score * boost))
                .collect::<Vec<_>>(),
            Some(_) => self.rescored(reader, &candidates, boost).ok()?,
        };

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

    /// Re-rank the graph's candidates against the full-precision vectors,
    /// keeping the best `k`.
    ///
    /// The graph stores `i8`, so the score it returns is a similarity in a
    /// space that is half a quantisation step away from the real one. The
    /// fast field still holds every vector as it was indexed, and reading
    /// `3k` of them costs a few microseconds against a scan that reads every
    /// one -- so there is no reason to return an approximate *score* just
    /// because the candidate set was found approximately.
    ///
    /// This buys two different things and both matter. It puts the true
    /// order back over the candidates the walk reached, which is recall; and
    /// it makes `score()` -- the thing a `script_score` multiplies a live
    /// counter by -- the exact similarity rather than a quantised one, which
    /// is correctness. The second holds even at a multiplier of 1.
    fn rescored(
        &self,
        reader: &SegmentReader,
        candidates: &[(DocId, Score)],
        boost: Score,
    ) -> tantivy::Result<Vec<(DocId, Score)>> {
        let ff = SegmentFastFields::open(&self.fields, reader)
            .map_err(|e| TantivyError::InvalidArgument(e.to_string()))?;
        let mut buf: Vec<f32> = Vec::with_capacity(self.vector.len());
        let mut scored: Vec<(DocId, Score)> = Vec::with_capacity(candidates.len());
        for &(doc, _) in candidates {
            buf.clear();
            ff.for_each_f64(self.slot, doc, |v| buf.push(v as f32));
            // Same rule as both other paths: a vector of the wrong length is
            // not scored against part of itself. It cannot normally happen
            // here -- the builder applied the rule too, so such a document
            // was never a node -- but the graph outlives the mapping and
            // agreeing with the scan costs one comparison.
            if buf.len() != self.vector.len() {
                continue;
            }
            scored.push((doc, self.similarity.score(&self.vector, &buf) * boost));
        }
        // Best first, ties on document id so the answer does not depend on
        // the order the graph happened to return its candidates in.
        scored.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        scored.truncate(self.k);
        Ok(scored)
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
/// How many neighbours to ask the graph for, or `None` to scan instead.
///
/// A pure function of four numbers, extracted from `graph_hits` so that it
/// can be asserted directly. It was inlined there, and a deliberate break
/// of the delete arithmetic went unnoticed by every test in the suite: an
/// integration test can see that the clause still used the graph and still
/// agreed with the scan, which is true for a wide range of wrong widths.
/// What it cannot see is *how many* candidates the rescoring pass got.
///
/// Three decisions live here:
///
/// 1. **Give up where the fetch would walk more than half the graph** --
///    the scan is both cheaper and exact there. That is the
///    deleted-into-uselessness segment, and it is also what stops a
///    pathological `k` from turning a graph walk into a slow full
///    traversal.
/// 2. **Decide that on the un-multiplied width.** Deciding it on the
///    over-fetched one would mean switching rescoring on had moved the line
///    by a factor of three: a segment that used the graph at `k=600` would
///    scan at `k=201`, and nothing about the answer would say why.
///    Rescoring may change how many candidates are examined, never whether
///    the graph is used.
/// 3. **Cover the deletes over the over-fetched count, not over `k`.** The
///    rescoring pass wants `3k` *live* candidates; asking for the width
///    that delivers `k` live ones and then raising the floor to `3k` gives
///    it `3k` candidates of which the dead share is still dead.
fn fetch_plan(want: usize, total: usize, deleted: usize, rescore: Option<usize>) -> Option<usize> {
    let base = fetch_width(want, total, deleted);
    if base * 2 > total {
        return None;
    }
    Some(match rescore {
        // Clamped to the same half-graph ceiling, so a large `k` rescores
        // fewer extras rather than tipping the clause into the scan.
        Some(m) => fetch_width(want.saturating_mul(m).min(total), total, deleted)
            .min(total / 2)
            .max(base),
        None => base,
    })
}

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
        let how = match (&graph, self.rescore) {
            // Which path answered is half the story now that the graph is
            // quantised: a reader of an explanation needs to know whether
            // the number in front of them came out of the `i8` codes or out
            // of the fast field.
            (Some(_), Some(m)) => format!(
                "{measure}, HNSW graph at ef={}, top {m}x rescored against the \
                 full-precision vectors",
                self.ef
            ),
            (Some(_), None) => format!("{measure}, HNSW graph at ef={}, quantised", self.ef),
            (None, _) => format!("{measure}, exhaustive"),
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
        return Err(WagonError::Query(format!(
            "field {field:?} holds {dims}-dimension vectors and the query gave \
             {}. A similarity between vectors of different lengths is a different \
             question, not a weaker answer",
            values.len()
        )));
    }
    if let Some(i) = values.iter().position(|v| !v.is_finite()) {
        return Err(WagonError::Query(format!(
            "the query vector for {field:?} has a non-finite value at position {i}"
        )));
    }
    Ok(values.to_vec())
}

#[cfg(test)]
mod fetch_tests {
    use super::{fetch_plan, fetch_width};

    /// The rescoring pass must get its `3k` candidates *alive*, which means
    /// covering the deletes over the over-fetched count and not over `k`.
    ///
    /// This test exists because the integration test that was supposed to
    /// cover it did not: breaking the arithmetic on purpose left the clause
    /// still using the graph and still agreeing with the scan, because a
    /// too-narrow fetch still delivers ten live documents. It delivers them
    /// from a candidate set a third the intended size, which is invisible
    /// from outside and is the whole point of the pass.
    #[test]
    fn the_delete_cover_is_computed_over_the_over_fetched_count() {
        // Half the segment dead, ten neighbours wanted, three times as many
        // candidates asked for. Covering 30 against a 50% death rate needs
        // about 60 plus its three sigma; covering 10 needs about 20, and
        // raising that floor to 30 would hand the rescoring pass 15 live
        // candidates where it asked for 30.
        let wide = fetch_plan(10, 1_200, 600, Some(3)).expect("the graph is still worth it");
        assert!(
            wide >= 60,
            "asked for {wide} candidates to get 30 live ones out of a segment \
             that is half dead"
        );
        // And it is the delete-aware width of 3k, not 3x the delete-aware
        // width of k -- those differ, and only the first is the right
        // answer.
        assert_eq!(wide, fetch_width(30, 1_200, 600).min(600));

        // With nothing deleted it is exactly the over-fetch and no more.
        assert_eq!(fetch_plan(10, 1_200, 0, Some(3)), Some(30));
        assert_eq!(fetch_plan(10, 1_200, 0, Some(1)), Some(10));
        assert_eq!(fetch_plan(10, 1_200, 0, None), Some(10));
    }

    /// Rescoring may change how many candidates are examined. It may never
    /// change whether the graph is used at all.
    #[test]
    fn the_multiplier_does_not_move_the_line_where_the_graph_gives_up() {
        for rescore in [None, Some(1), Some(3), Some(10)] {
            // 300 of 1,200 is inside the half-graph line whatever the
            // multiplier; 900 is outside it whatever the multiplier.
            assert!(
                fetch_plan(300, 1_200, 0, rescore).is_some(),
                "{rescore:?} gave up at k=300 of 1,200"
            );
            assert!(
                fetch_plan(900, 1_200, 0, rescore).is_none(),
                "{rescore:?} used the graph at k=900 of 1,200"
            );
            // And the over-fetch never walks more than half the graph.
            let fetch = fetch_plan(300, 1_200, 0, rescore).expect("some");
            assert!(fetch <= 600, "{rescore:?} fetched {fetch} of 1,200");
        }
    }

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
