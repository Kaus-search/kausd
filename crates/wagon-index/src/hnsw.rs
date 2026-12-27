//! A hierarchical navigable small-world graph, written here rather than
//! taken from a crate.
//!
//! [ADR 0004](../../../docs/adr/0004-vector-search.md) set three conditions
//! for an approximate index: measured recall against brute force published
//! next to the latency, a reproducible build, and no C++ toolchain added to
//! `cargo install`. `hnsw_rs` documents insertion-race deviation and has no
//! seed API, so it fails the second; `usearch` fails the third. A graph is a
//! few hundred lines and the alternative is a dependency this project cannot
//! fix, so it is here.
//!
//! **Reproducible means reproducible.** A node's level comes from hashing its
//! document id, not from an RNG, so the graph does not depend on insertion
//! order, thread count or a seed that somebody forgets to set. Build the same
//! segment twice and you get the same graph, which is what makes a recall
//! number mean anything a month later.
//!
//! The search is the usual one: descend the layers greedily, then run a
//! best-first search with a candidate list of `ef` at the bottom. What is
//! deliberately *not* here is deletion and incremental update -- a Tantivy
//! segment is immutable, so a graph is built once for a segment and thrown
//! away with it. [`crate::vectors`] is where that lifecycle lives.
//!
//! **The graph stores `i8`, not `f32`.** See `quantise` for the scheme and
//! what was rejected. The short version: the graph is a *candidate
//! generator*, not a store of truth -- the fast field still holds every
//! vector in full precision, and `wagon-query` rescores what the graph hands
//! it against those. So the only thing a quantised graph can cost is the
//! occasional neighbour that the walk never visits, which is measurable, and
//! it is measured in `docs/vector-search.md`.
//!
//! **Why this is in `wagon-index` and not `wagon-query`.** It started in the
//! query crate, which is where it is used; it has to be here because it is
//! also *built* here, when a commit seals a segment, and `wagon-query`
//! depends on `wagon-index` rather than the other way round. `wagon-query`
//! re-exports it, so `wagon_query::hnsw` -- the path the recall suite and the
//! documentation both name -- still resolves.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};

use wagon_core::schema::Similarity;

/// Neighbours kept per node, above the bottom layer.
///
/// 16 is the figure the HNSW paper uses for its general-purpose setting and
/// what every implementation defaults to. Higher is better recall and more
/// memory; the bottom layer gets twice this, as the paper prescribes,
/// because that is the layer every search ends in.
const M: usize = 16;

/// Candidate-list width while building. Wider finds better neighbours and
/// costs build time only, which is paid once per segment.
const EF_CONSTRUCTION: usize = 200;

/// Level assignment is geometric with this factor, so each layer up holds
/// about `1/e` of the one below it.
const LEVEL_FACTOR: f64 = 0.36067; // 1 / ln(M)

/// A vector and the document it belongs to.
pub struct Point<'a> {
    pub doc: u32,
    pub vector: &'a [f32],
}

/// An immutable graph over one segment's vectors, held as `i8`.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Hnsw {
    /// Flattened quantised vectors, `dims` apart. Node `i`'s dimension `j`
    /// reconstructs as `codes[i * dims + j] as f32 * scales[i]`.
    codes: Vec<i8>,
    /// `scales[i]` is node `i`'s quantisation step. One `f32` a node, not one
    /// a dimension -- see `quantise`.
    scales: Vec<f32>,
    dims: usize,
    /// `docs[i]` is the Tantivy doc id of node `i`.
    docs: Vec<u32>,
    /// `layers[l][i]` holds node `i`'s neighbours on layer `l`. A node that
    /// does not reach layer `l` has an empty slice there.
    layers: Vec<Vec<Vec<u32>>>,
    entry: Option<u32>,
    similarity: Similarity,
    /// `code_norms[i]` is `sqrt(sum of squares of node i's codes)` -- the
    /// length of the *code* vector, before the scale is applied.
    ///
    /// Only cosine needs it, and cosine needs only this: the scale cancels
    /// out of a cosine (see `quantise`), so the reconstructed length never
    /// has to be formed. It is here because computing it inside the distance
    /// function would mean recomputing the same two square roots millions of
    /// times during a build.
    ///
    /// Derived, not stored: a pure function of `codes`, so writing it would
    /// grow every graph file by 4 bytes a node to hold something the reader
    /// recomputes in one pass. `load` fills it in.
    #[serde(skip)]
    code_norms: Vec<f32>,
}

/// Quantise one vector to `i8`, returning the scale that reconstructs it.
///
/// # The scheme, and what was rejected
///
/// **Per-vector, symmetric, max-absolute.** `scale = max|x| / 127` and
/// `code = round(x / scale)`, so the codes land in `-127..=127` and the
/// reconstruction is `code * scale`. One `f32` a vector on top of one byte a
/// dimension: at 768 dimensions that is 772 bytes against 3,072, and the
/// per-vector scale is 0.5% of the saving it enables.
///
/// *Per-dimension min/max* (what FAISS's `SQ8` does) was rejected. It is the
/// better fit when dimensions have wildly different ranges, which is the
/// case for raw feature vectors and is not the case for the output of an
/// embedding model, where every dimension comes out of the same trained
/// projection. It also costs `2 * dims` floats a *segment* -- negligible --
/// but its asymmetric offset is what kills it: reconstructing `s_j * q_j +
/// o_j` means a dot product no longer factorises into an integer sum times a
/// scalar, so every comparison pays a per-dimension float multiply and the
/// arithmetic saving goes with it.
///
/// *A global scale over the whole segment* was rejected because it is the
/// same number of bytes as a per-vector one and strictly worse: one short
/// vector among long ones gets crushed into a handful of levels, and
/// embedding corpora are not length-normalised in general -- the mapping
/// offers cosine precisely because callers do not normalise.
///
/// *Asymmetric (zero-point) quantisation* was rejected because embedding
/// dimensions are roughly centred on zero, so the extra level a zero-point
/// buys is worth less than the integer arithmetic it costs.
///
/// # Why this scheme is exactly right for cosine
///
/// Cosine is scale-invariant, and so is this quantiser's only free
/// parameter. `cos(x̂, ŷ)` works out to `(q_x · q_y) / (|q_x| |q_y|)` -- the
/// scales cancel completely. So for a cosine field the stored scale cannot
/// bias a similarity at all, and the entire error is the direction error
/// from rounding, bounded by half a step per dimension. A test asserts the
/// cancellation.
///
/// **L2 and dot product are not scale-invariant** and do see the magnitude
/// error: `|x - x̂| <= sqrt(dims) * scale / 2`. They are supported rather
/// than refused because the error is bounded, small and -- for L2 -- mostly
/// common-mode between candidates, and because `wagon-query` rescores the
/// graph's output against the full-precision fast field, so a quantised
/// distance decides *which* documents are looked at and never what they
/// score.
/// Euclidean length of a full-precision vector. Used for the query, which is
/// the one vector in a search that is not quantised.
fn norm_of(v: &[f32]) -> f32 {
    let mut n = 0.0f32;
    for x in v {
        n += x * x;
    }
    n.sqrt()
}

fn quantise(v: &[f32], out: &mut Vec<i8>) -> f32 {
    let peak = v.iter().fold(0.0f32, |m, x| m.max(x.abs()));
    if peak == 0.0 || !peak.is_finite() {
        // A zero vector has no direction and nothing to scale. Codes of zero
        // and a scale of zero reconstruct it exactly, and every distance
        // function already has a branch for a zero-length operand.
        out.extend(std::iter::repeat_n(0i8, v.len()));
        return 0.0;
    }
    let scale = peak / 127.0;
    for &x in v {
        // `round` is ties-away-from-zero and deterministic, which matters:
        // the graph's whole claim is that building it twice gives the same
        // edges, and a quantiser that rounded differently on two machines
        // would break that before a single edge was chosen.
        out.push((x / scale).round().clamp(-127.0, 127.0) as i8);
    }
    scale
}

/// How many nodes a segment needs before a graph is worth building.
///
/// Below this, walking every vector is faster than walking a graph over
/// them, and it is exact. The graph's whole justification is that it beats
/// the scan, so where it does not, there is no reason to run it.
pub const MIN_NODES_FOR_GRAPH: usize = 1_000;

impl Hnsw {
    /// Build over a segment's points.
    ///
    /// Points are sorted by document id first, so the build order -- and
    /// therefore the graph -- does not depend on the order the caller
    /// happened to walk the segment in.
    pub fn build(mut points: Vec<Point<'_>>, dims: usize, similarity: Similarity) -> Hnsw {
        points.sort_by_key(|p| p.doc);

        let n = points.len();
        let mut codes = Vec::with_capacity(n * dims);
        let mut scales = Vec::with_capacity(n);
        let mut docs = Vec::with_capacity(n);
        for p in &points {
            // Quantised on the way in, so every distance the build takes is
            // a distance in the space the search will walk. Building over
            // `f32` and searching over `i8` would choose edges for a
            // geometry the query path does not have.
            scales.push(quantise(p.vector, &mut codes));
            docs.push(p.doc);
        }

        let levels: Vec<usize> = docs.iter().map(|d| level_of(*d)).collect();
        let top = levels.iter().copied().max().unwrap_or(0);

        let mut g = Hnsw {
            codes,
            scales,
            dims,
            docs,
            layers: vec![vec![Vec::new(); n]; top + 1],
            entry: None,
            similarity,
            code_norms: Vec::new(),
        };
        g.rebuild_norms();
        if n == 0 {
            return g;
        }

        // Insert in order of descending level, so that when a node is
        // inserted every node that could serve as its entry point already
        // exists. Ties break on document id, so the order -- and therefore
        // the graph -- never depends on how the caller walked the segment.
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by_key(|&i| (Reverse(levels[i]), g.docs[i]));

        let mut entry = order[0];
        g.entry = Some(entry as u32);

        for &i in &order[1..] {
            let level = levels[i];
            let entry_level = levels[entry];

            // Descend greedily through the layers above this node's own.
            let mut current = entry;
            for l in ((level + 1)..=entry_level).rev() {
                current = g.greedy(l, current, i);
            }

            // The whole candidate list is carried down to the next layer,
            // not just its closest member. Collapsing it to one entry point
            // throws away everything the layer above learned and leaves the
            // next search to rediscover it from a single node: measured over
            // 20,000 vectors of 64 dimensions, that needed ef=256 to reach
            // the recall this reaches at ef=64.
            let mut entries: Vec<usize> = vec![current];
            for l in (0..=level.min(entry_level)).rev() {
                let width = if l == 0 { M * 2 } else { M };
                let found = g.search_layer(l, &entries, i, EF_CONSTRUCTION);
                let chosen = g.select(i, &found, width);

                for &nb in &chosen {
                    g.layers[l][i].push(nb);
                    g.layers[l][nb as usize].push(i as u32);
                }
                // Anyone who went over keeps only their closest.
                for &nb in &chosen {
                    let nb = nb as usize;
                    if g.layers[l][nb].len() > width {
                        let current_nbs: Vec<(u32, f32)> = g.layers[l][nb]
                            .iter()
                            .map(|&o| (o, g.distance(nb, o as usize)))
                            .collect();
                        g.layers[l][nb] = g.select(nb, &current_nbs, width);
                    }
                }
                // Everything this layer found becomes the next layer's
                // starting set.
                entries = found.iter().map(|(n, _)| *n as usize).collect();
                if entries.is_empty() {
                    entries = vec![current];
                }
            }

            if level > entry_level {
                entry = i;
                g.entry = Some(i as u32);
            }
        }

        g
    }

    /// The `k` nearest documents to `query`, best first.
    ///
    /// `ef` is the candidate list width: higher is better recall and more
    /// work, and it is the only knob. It is clamped to at least `k`, because
    /// a list narrower than the answer cannot hold the answer.
    pub fn search(&self, query: &[f32], k: usize, ef: usize) -> Vec<(u32, f32)> {
        if self.docs.is_empty() || k == 0 {
            return Vec::new();
        }
        let Some(entry) = self.entry else {
            return Vec::new();
        };
        let ef = ef.max(k);
        // Once per search, not once per node visited.
        let qnorm = norm_of(query);

        let mut current = entry as usize;
        for l in (1..self.layers.len()).rev() {
            current = self.greedy_to(l, current, query, qnorm);
        }
        let found = self.search_layer_to(0, &[current], query, qnorm, ef);

        let mut out: Vec<(u32, f32)> = found
            .into_iter()
            .map(|(i, d)| (self.docs[i as usize], 1.0 - d))
            .collect();
        out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out.truncate(k);
        out
    }

    pub fn len(&self) -> usize {
        self.docs.len()
    }

    /// The length of the vectors this graph was built over.
    ///
    /// The query path checks it. A graph on disk outlives the mapping that
    /// produced it, and a mapping edited from 64 dimensions to 128 would
    /// otherwise be answered by a graph that measures a different distance --
    /// quietly, and with every neighbour wrong.
    pub fn dims(&self) -> usize {
        self.dims
    }

    /// The measure this graph's edges were chosen under. Checked for the same
    /// reason as [`Hnsw::dims`]: a graph navigable under cosine is not
    /// navigable under L2.
    pub fn similarity(&self) -> Similarity {
        self.similarity
    }

    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }

    /// Neighbour count of a node on a layer. For diagnostics.
    pub fn degree_at(&self, layer: usize, node: usize) -> usize {
        self.layers
            .get(layer)
            .and_then(|l| l.get(node))
            .map_or(0, Vec::len)
    }

    fn codes_of(&self, i: usize) -> &[i8] {
        &self.codes[i * self.dims..(i + 1) * self.dims]
    }

    /// Node `i`'s vector, reconstructed from its codes.
    ///
    /// Allocates, so it is not on any hot path -- the distance functions work
    /// on the codes directly. It exists for tests and for anyone who needs to
    /// see what the graph actually holds.
    pub fn reconstructed(&self, i: usize) -> Vec<f32> {
        let s = self.scales[i];
        self.codes_of(i).iter().map(|&c| c as f32 * s).collect()
    }

    /// Dot product of two nodes' *codes*, exactly.
    ///
    /// Integer, and that is the point: `i8 * i8` is at most 16,129, and
    /// `wagon-schema` caps a `dense_vector` at 8,192 dimensions, so the sum
    /// cannot exceed 132 million and an `i32` holds it with a factor of 16
    /// to spare. No rounding happens anywhere in it.
    ///
    /// That is *stronger* reproducibility than the `f32` version this
    /// replaced, which had to document that it summed in index order because
    /// float addition is not associative. Integer addition is, so this
    /// returns the same value whatever order a future vectorised version
    /// accumulates in -- and two nearly-tied neighbours are resolved the same
    /// way on every machine.
    fn dot_codes(&self, a: usize, b: usize) -> i32 {
        let (ca, cb) = (self.codes_of(a), self.codes_of(b));
        let mut acc: i32 = 0;
        for (x, y) in ca.iter().zip(cb) {
            acc += i32::from(*x) * i32::from(*y);
        }
        acc
    }

    /// Distance between two nodes, so lower is nearer. The schema speaks in
    /// similarity, where higher is nearer, and this is `1 - that`.
    ///
    /// Written out per measure rather than deferred to `Similarity::score`,
    /// which would need both vectors reconstructed into a buffer first.
    /// During a build each node is compared against hundreds of others, so
    /// that allocation and that second pass are most of the arithmetic.
    fn distance(&self, a: usize, b: usize) -> f32 {
        match self.similarity {
            Similarity::Cosine => {
                // The scales cancel: `cos = s_a s_b (q_a·q_b) / (s_a|q_a| ·
                // s_b|q_b|)`. See `quantise` -- this is why a per-vector
                // symmetric scale is the right scheme for a cosine field.
                let denom = self.code_norms[a] * self.code_norms[b];
                if denom == 0.0 {
                    // A zero vector has no direction; score 0.0, distance 1.0.
                    return 1.0;
                }
                1.0 - (1.0 + self.dot_codes(a, b) as f32 / denom) / 2.0
            }
            Similarity::DotProduct => {
                1.0 - self.scales[a] * self.scales[b] * self.dot_codes(a, b) as f32
            }
            // **Not** the expanded `|x|^2 - 2x·y + |y|^2`, which would let
            // the integer dot product do the work here as it does above. The
            // expansion cancels: for two nearby vectors the three terms are
            // each about `|x|^2` and the answer is about zero, so an `f32`
            // keeps none of it. Measured, the self-distance of a node came
            // out as 4.9e-4 instead of 0, which is larger than the gap
            // between a node's first and tenth neighbour -- the expansion
            // reorders exactly the candidates L2 exists to tell apart.
            //
            // Differencing first has no cancellation and costs a float
            // multiply a dimension. An L2 field builds slower than a cosine
            // one and answers correctly, which is the right way round.
            Similarity::L2 => {
                let (sa, sb) = (self.scales[a], self.scales[b]);
                let (ca, cb) = (self.codes_of(a), self.codes_of(b));
                let mut d2 = 0.0f32;
                for (x, y) in ca.iter().zip(cb) {
                    let d = f32::from(*x) * sa - f32::from(*y) * sb;
                    d2 += d * d;
                }
                1.0 - 1.0 / (1.0 + d2.sqrt())
            }
        }
    }

    /// Distance from a node to the query, given the query's precomputed
    /// length.
    ///
    /// **Asymmetric: the query is never quantised.** Quantising it too would
    /// turn the integer dot product above into the inner loop here as well,
    /// which is faster -- and it would add a second rounding error to every
    /// comparison in the search, on the one vector the search has in full
    /// precision for free. Recall is the bar this feature is judged on, so
    /// the error that could have been avoided is avoided.
    ///
    /// The query's norm is the same for every node visited in a search, so
    /// it is computed once in `search` and passed down rather than
    /// recomputed at each of the hundreds of nodes a walk touches.
    fn distance_to(&self, i: usize, query: &[f32], qnorm: f32) -> f32 {
        if query.len() != self.dims {
            // The query path checks `dims()` before it gets here; a caller
            // that did not gets the furthest possible distance rather than a
            // score over a prefix of the vector.
            return 1.0;
        }
        let codes = self.codes_of(i);
        match self.similarity {
            Similarity::Cosine | Similarity::DotProduct => {
                let mut dot = 0.0f32;
                for (c, y) in codes.iter().zip(query) {
                    dot += f32::from(*c) * y;
                }
                match self.similarity {
                    Similarity::DotProduct => 1.0 - self.scales[i] * dot,
                    // The node's scale cancels here too, against its own
                    // code norm, so the query's length is the only one that
                    // has to be formed.
                    _ => {
                        let denom = self.code_norms[i] * qnorm;
                        if denom == 0.0 {
                            return 1.0;
                        }
                        1.0 - (1.0 + dot / denom) / 2.0
                    }
                }
            }
            // Differenced rather than expanded, for the reason `distance`
            // gives at length.
            Similarity::L2 => {
                let s = self.scales[i];
                let mut d2 = 0.0f32;
                for (c, y) in codes.iter().zip(query) {
                    let d = f32::from(*c) * s - y;
                    d2 += d * d;
                }
                1.0 - 1.0 / (1.0 + d2.sqrt())
            }
        }
    }

    fn greedy(&self, layer: usize, from: usize, target: usize) -> usize {
        let mut current = from;
        let mut best = self.distance(current, target);
        loop {
            let mut moved = false;
            for &nb in &self.layers[layer][current] {
                let d = self.distance(nb as usize, target);
                if d < best {
                    best = d;
                    current = nb as usize;
                    moved = true;
                }
            }
            if !moved {
                return current;
            }
        }
    }

    fn greedy_to(&self, layer: usize, from: usize, query: &[f32], qnorm: f32) -> usize {
        let mut current = from;
        let mut best = self.distance_to(current, query, qnorm);
        loop {
            let mut moved = false;
            for &nb in &self.layers[layer][current] {
                let d = self.distance_to(nb as usize, query, qnorm);
                if d < best {
                    best = d;
                    current = nb as usize;
                    moved = true;
                }
            }
            if !moved {
                return current;
            }
        }
    }

    fn search_layer(
        &self,
        layer: usize,
        entries: &[usize],
        target: usize,
        ef: usize,
    ) -> Vec<(u32, f32)> {
        self.best_first(layer, entries, ef, |i| self.distance(i, target))
    }

    fn search_layer_to(
        &self,
        layer: usize,
        entries: &[usize],
        query: &[f32],
        qnorm: f32,
        ef: usize,
    ) -> Vec<(u32, f32)> {
        self.best_first(layer, entries, ef, |i| self.distance_to(i, query, qnorm))
    }

    /// The shared engine: expand the nearest unvisited candidate until none
    /// can improve on the worst of the `ef` best found.
    fn best_first(
        &self,
        layer: usize,
        entries: &[usize],
        ef: usize,
        dist: impl Fn(usize) -> f32,
    ) -> Vec<(u32, f32)> {
        let mut visited: HashSet<u32> = HashSet::new();
        // Nearest first.
        let mut candidates: BinaryHeap<Reverse<Ranked>> = BinaryHeap::new();
        // Furthest first, so the worst of the best is at the top.
        let mut best: BinaryHeap<Ranked> = BinaryHeap::new();

        for &e in entries {
            if !visited.insert(e as u32) {
                continue;
            }
            let d = dist(e);
            candidates.push(Reverse(Ranked(d, e as u32)));
            best.push(Ranked(d, e as u32));
        }

        while let Some(Reverse(Ranked(d, node))) = candidates.pop() {
            if let Some(Ranked(worst, _)) = best.peek() {
                if d > *worst && best.len() >= ef {
                    break;
                }
            }
            for &nb in &self.layers[layer][node as usize] {
                if !visited.insert(nb) {
                    continue;
                }
                let nd = dist(nb as usize);
                let worst = best.peek().map_or(f32::INFINITY, |Ranked(w, _)| *w);
                if best.len() < ef || nd < worst {
                    candidates.push(Reverse(Ranked(nd, nb)));
                    best.push(Ranked(nd, nb));
                    if best.len() > ef {
                        best.pop();
                    }
                }
            }
        }

        let mut out: Vec<(u32, f32)> = best.into_iter().map(|Ranked(d, i)| (i, d)).collect();
        out.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        out
    }

    /// Pick up to `width` neighbours from `found`.
    ///
    /// The paper's heuristic: drop a candidate that sits closer to a
    /// neighbour already chosen than to the new node. That spreads edges out
    /// in direction instead of filling them all with one dense cluster, and
    /// it is what makes recall survive clustered data.
    ///
    /// **And then backfill.** The heuristic alone leaves the graph far too
    /// sparse, and the sparser it gets the worse it navigates: measured over
    /// 50,000 vectors of 256 dimensions, pruning without backfill recalled
    /// 0.37 at ef=128 where it now manages 0.98. The paper calls this
    /// `keepPrunedConnections` and it is not optional at any realistic
    /// width -- in high dimensions almost every candidate loses the
    /// heuristic, so almost every node ends up with a handful of edges.
    fn select(&self, node: usize, found: &[(u32, f32)], width: usize) -> Vec<u32> {
        let mut sorted: Vec<(u32, f32)> = found
            .iter()
            .copied()
            .filter(|(i, _)| *i as usize != node)
            .collect();
        sorted.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        sorted.dedup_by_key(|(i, _)| *i);

        let mut chosen: Vec<u32> = Vec::with_capacity(width);
        let mut pruned: Vec<u32> = Vec::new();
        for (cand, to_node) in &sorted {
            if chosen.len() >= width {
                break;
            }
            let closer_to_a_neighbour = chosen
                .iter()
                .any(|&c| self.distance(*cand as usize, c as usize) < *to_node);
            if closer_to_a_neighbour {
                pruned.push(*cand);
            } else {
                chosen.push(*cand);
            }
        }
        // Fill the rest from what the heuristic turned away, nearest first.
        for cand in pruned {
            if chosen.len() >= width {
                break;
            }
            chosen.push(cand);
        }
        chosen
    }
}

/// A distance and a node, ordered by distance. Furthest is greatest, so a
/// `BinaryHeap` of these has the worst at the top.
#[derive(Clone, Copy, PartialEq)]
struct Ranked(f32, u32);

impl Eq for Ranked {}

impl Ord for Ranked {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0
            .total_cmp(&other.0)
            .then_with(|| self.1.cmp(&other.1))
    }
}

impl PartialOrd for Ranked {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// A node's top layer, from its document id alone.
///
/// The usual implementation draws this from an RNG, which makes the graph
/// depend on a seed and on the order inserts happened to run in. Hashing the
/// id instead gives the same distribution and the same graph every time,
/// which is the difference between a recall figure that can be reproduced
/// and one that was true once.
fn level_of(doc: u32) -> usize {
    // SplitMix64, for a well-mixed value from a small integer.
    let mut z = (doc as u64).wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    // Into (0, 1], then the geometric draw the paper uses.
    let u = ((z >> 11) as f64 + 1.0) / ((1u64 << 53) as f64 + 1.0);
    let level = (-u.ln() * LEVEL_FACTOR).floor();
    // A ceiling keeps one unlucky hash from making a tower of empty layers.
    (level as usize).min(16)
}

// ---------------------------------------------------------------------------
// Persistence
//
// A graph is built from a segment and belongs to it: same vectors, same doc
// ids, immutable once written. Rebuilding it on every open costs about eleven
// minutes a million vectors at the current build rate, which is a cost the
// read path should never pay. So it is written beside its segment and read
// back.
//
// The payload is bincode, as `wagon-counters` and `wagon-docstore` already do.
// Ahead of it sits a magic number and a format version, because bincode has
// neither: without them a file from a future layout is decoded as though it
// were this one, and the failure arrives later as a wrong answer rather than
// at the open as a refusal.
// ---------------------------------------------------------------------------

/// Marks a file as a Wagon HNSW graph. Checked on read.
/// The project's former name, kept because it is in every graph file on disk.
const HNSW_MAGIC: &[u8; 8] = b"KAUSHNSW";

/// The on-disk layout's version. Raise it whenever `Hnsw`'s fields change in
/// a way that makes an older file decode wrongly rather than fail.
///
/// **2: vectors are `i8` codes and a per-vector scale, not `f32`.** A
/// version-1 file is a `Vec<f32>` where this expects a `Vec<i8>` followed by
/// a `Vec<f32>`; bincode would read the leading length word, take four times
/// as many bytes as it should for the codes, and either fail somewhere in
/// the middle or -- worse -- succeed on a graph whose every distance is
/// nonsense. Refusing it by version means the segment scans until a merge
/// rebuilds the graph, which is exactly the designed fallback.
const HNSW_FORMAT_VERSION: u32 = 2;

/// What can go wrong reading or writing a graph.
#[derive(Debug, thiserror::Error)]
pub enum HnswIoError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("encoding: {0}")]
    Codec(#[from] bincode::Error),
    #[error(
        "not a Wagon HNSW graph: expected magic {expected:?}, found {found:?}. \
         The file is something else, or truncated before its header"
    )]
    BadMagic { expected: [u8; 8], found: [u8; 8] },
    #[error(
        "HNSW graph is format version {found}, and this build reads version \
         {supported}. Delete it and let the segment rebuild its graph"
    )]
    BadVersion { found: u32, supported: u32 },
}

impl Hnsw {
    /// Write the graph: magic, version, then the bincode payload.
    pub fn write_to<W: std::io::Write>(&self, w: &mut W) -> Result<(), HnswIoError> {
        w.write_all(HNSW_MAGIC)?;
        w.write_all(&HNSW_FORMAT_VERSION.to_le_bytes())?;
        bincode::serialize_into(w, self)?;
        Ok(())
    }

    /// Read a graph back, refusing anything this build does not understand.
    pub fn read_from<R: std::io::Read>(r: &mut R) -> Result<Hnsw, HnswIoError> {
        let mut magic = [0u8; 8];
        r.read_exact(&mut magic)?;
        if &magic != HNSW_MAGIC {
            return Err(HnswIoError::BadMagic {
                expected: *HNSW_MAGIC,
                found: magic,
            });
        }
        let mut v = [0u8; 4];
        r.read_exact(&mut v)?;
        let found = u32::from_le_bytes(v);
        if found != HNSW_FORMAT_VERSION {
            return Err(HnswIoError::BadVersion {
                found,
                supported: HNSW_FORMAT_VERSION,
            });
        }
        let mut g: Hnsw = bincode::deserialize_from(r)?;
        // The norms are `#[serde(skip)]`, so they come back empty and every
        // distance would index out of bounds. Recompute them here, which is
        // one pass over the codes and the reason the fields are not written
        // to disk in the first place.
        g.rebuild_norms();
        Ok(g)
    }

    /// Recompute the derived norms. Called after building and after
    /// deserialising, so the two produce the same arrays by construction
    /// rather than by two implementations agreeing.
    ///
    /// `code_norms` is summed in `i64` and converted once: the sum of
    /// squares of 8,192 codes reaches 132 million, which is past the 16.7
    /// million where consecutive `f32`s stop being one apart, so an `f32`
    /// accumulator would quietly lose the low bits of a long vector.
    fn rebuild_norms(&mut self) {
        let n = self.docs.len();
        self.code_norms = (0..n)
            .map(|i| {
                let sq: i64 = self
                    .codes_of(i)
                    .iter()
                    .map(|&c| i64::from(c) * i64::from(c))
                    .sum();
                (sq as f64).sqrt() as f32
            })
            .collect::<Vec<f32>>();
    }

    /// Write the graph to a path, creating or truncating it.
    pub fn save(&self, path: impl AsRef<std::path::Path>) -> Result<(), HnswIoError> {
        let f = std::fs::File::create(path)?;
        let mut w = std::io::BufWriter::new(f);
        self.write_to(&mut w)?;
        // A graph half-written is a graph that answers wrongly, so the flush
        // is checked rather than left to the drop.
        std::io::Write::flush(&mut w)?;
        Ok(())
    }

    /// Read a graph from a path.
    pub fn load(path: impl AsRef<std::path::Path>) -> Result<Hnsw, HnswIoError> {
        let f = std::fs::File::open(path)?;
        let mut r = std::io::BufReader::new(f);
        Hnsw::read_from(&mut r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The integer distance path must agree with reconstructing both vectors
    /// and calling `Similarity::score` on them.
    ///
    /// This used to assert bit-identity, which was the right bar when both
    /// sides were the same `f32` sum in the same order. It cannot be now:
    /// `distance` sums `i32` products exactly and scales once at the end,
    /// and `Similarity::score` sums `f32` products with a rounding error at
    /// every step. **The integer path is the more exact of the two**, so the
    /// tolerance here is the float path's error, not this one's.
    ///
    /// What bit-identity was protecting -- that two builds break a tie the
    /// same way -- is protected better than before: integer addition is
    /// associative, so `dot_codes` has no order-dependence left to document.
    #[test]
    fn the_integer_distance_agrees_with_the_reconstructed_vectors() {
        for similarity in [Similarity::Cosine, Similarity::DotProduct, Similarity::L2] {
            let dims = 48;
            let vectors = corpus(200, dims);
            let points: Vec<Point<'_>> = vectors
                .iter()
                .enumerate()
                .map(|(i, v)| Point {
                    doc: i as u32,
                    vector: v,
                })
                .collect();
            let g = Hnsw::build(points, dims, similarity);

            for a in 0..g.len() {
                for b in 0..g.len() {
                    let fast = g.distance(a, b);
                    let slow = 1.0 - similarity.score(&g.reconstructed(a), &g.reconstructed(b));
                    assert!(
                        (fast - slow).abs() < 1e-5,
                        "{similarity:?}: node {a} to {b}: integer {fast} vs float {slow}"
                    );
                }
            }

            // And the query path, with a query that is not in the graph and
            // is not quantised.
            let queries = corpus(20, dims);
            for q in &queries {
                let qnorm = norm_of(q);
                for i in 0..g.len() {
                    let fast = g.distance_to(i, q, qnorm);
                    let slow = 1.0 - similarity.score(&g.reconstructed(i), q);
                    assert!(
                        (fast - slow).abs() < 1e-5,
                        "{similarity:?}: query path differs at {i}: {fast} vs {slow}"
                    );
                }
            }
        }
    }

    /// Quantisation is lossy by construction, and this is the bound it
    /// promises: no component moves by more than half a step.
    ///
    /// Without it the scheme could be wrong by an arbitrary amount and every
    /// recall figure would still look plausible -- a graph navigates fine
    /// over a space that is uniformly distorted, right up until it is
    /// compared against the full-precision answer.
    #[test]
    fn no_component_moves_by_more_than_half_a_step() {
        let dims = 64;
        let vectors = corpus(300, dims);
        let points: Vec<Point<'_>> = vectors
            .iter()
            .enumerate()
            .map(|(i, v)| Point {
                doc: i as u32,
                vector: v,
            })
            .collect();
        let g = Hnsw::build(points, dims, Similarity::Cosine);

        for (i, original) in vectors.iter().enumerate() {
            let back = g.reconstructed(i);
            let half_step = g.scales[i] / 2.0;
            for (j, (x, y)) in original.iter().zip(&back).enumerate() {
                assert!(
                    (x - y).abs() <= half_step * 1.000_01,
                    "node {i} dimension {j}: {x} became {y}, {} off a half-step of {half_step}",
                    (x - y).abs()
                );
            }
        }
    }

    /// The property that makes a per-vector symmetric scale the right scheme
    /// for cosine: the scale cancels, so a vector and the same vector ten
    /// times longer quantise to the same codes and score identically.
    ///
    /// A global or per-dimension scale would fail this, and that is the
    /// whole argument in `quantise`'s comment made checkable.
    #[test]
    fn the_scale_cancels_out_of_a_cosine() {
        let dims = 32;
        let base = corpus(40, dims);
        let short: Vec<Vec<f32>> = base.iter().map(|v| v.to_vec()).collect();
        let long: Vec<Vec<f32>> = base
            .iter()
            .map(|v| v.iter().map(|x| x * 1_000.0).collect())
            .collect();

        let build = |vs: &[Vec<f32>]| {
            let points: Vec<Point<'_>> = vs
                .iter()
                .enumerate()
                .map(|(i, v)| Point {
                    doc: i as u32,
                    vector: v,
                })
                .collect();
            Hnsw::build(points, dims, Similarity::Cosine)
        };
        let a = build(&short);
        let b = build(&long);

        for i in 0..a.len() {
            assert_eq!(a.codes_of(i), b.codes_of(i), "codes differ at {i}");
            for j in 0..a.len() {
                assert_eq!(
                    a.distance(i, j).to_bits(),
                    b.distance(i, j).to_bits(),
                    "cosine between {i} and {j} moved when the vectors were scaled"
                );
            }
        }
    }

    /// A zero vector has no direction. Every measure must put it at the
    /// furthest distance rather than produce a NaN -- which a cosine would,
    /// since its denominator is zero, and an L2 would if the clamp were
    /// missing.
    #[test]
    fn a_zero_vector_never_produces_a_nan() {
        let dims = 8;
        let vectors = [vec![0.0f32; dims], vec![1.0f32; dims]];
        for similarity in [Similarity::Cosine, Similarity::DotProduct, Similarity::L2] {
            let points: Vec<Point<'_>> = vectors
                .iter()
                .enumerate()
                .map(|(i, v)| Point {
                    doc: i as u32,
                    vector: v,
                })
                .collect();
            let g = Hnsw::build(points, dims, similarity);
            assert_eq!(g.scales[0], 0.0, "a zero vector has nothing to scale");
            assert_eq!(g.reconstructed(0), vec![0.0f32; dims]);
            for a in 0..2 {
                for b in 0..2 {
                    assert!(!g.distance(a, b).is_nan(), "{similarity:?} {a}->{b}");
                }
                assert!(!g.distance_to(a, &vectors[0], 0.0).is_nan());
            }
        }
    }

    /// A graph read back from disk must answer identically. The norms are
    /// not written, so this is what catches a `load` that forgets to rebuild
    /// them -- without this the fields are empty and the first query panics.
    #[test]
    fn a_loaded_graph_has_its_derived_norms() {
        let dims = 32;
        let vectors = corpus(300, dims);
        let points: Vec<Point<'_>> = vectors
            .iter()
            .enumerate()
            .map(|(i, v)| Point {
                doc: i as u32,
                vector: v,
            })
            .collect();
        let g = Hnsw::build(points, dims, Similarity::Cosine);

        let mut buf = Vec::new();
        g.write_to(&mut buf).unwrap();
        let back = Hnsw::read_from(&mut buf.as_slice()).unwrap();

        assert_eq!(
            back.code_norms.len(),
            g.code_norms.len(),
            "the derived norms were not rebuilt"
        );
        assert_eq!(back.code_norms, g.code_norms);
        let q = &corpus(1, dims)[0];
        assert_eq!(g.search(q, 10, 64), back.search(q, 10, 64));
    }

    /// A deterministic pseudo-random corpus, so a recall figure is a fact
    /// about the graph and not about today's dice.
    fn corpus(n: usize, dims: usize) -> Vec<Vec<f32>> {
        let mut state = 0x243F_6A88_85A3_08D3u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            ((state >> 11) as f64 / (1u64 << 53) as f64) as f32 - 0.5
        };
        (0..n)
            .map(|_| {
                let v: Vec<f32> = (0..dims).map(|_| next()).collect();
                let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-9);
                v.into_iter().map(|x| x / norm).collect()
            })
            .collect()
    }

    fn graph(vectors: &[Vec<f32>], dims: usize) -> Hnsw {
        let points: Vec<Point<'_>> = vectors
            .iter()
            .enumerate()
            .map(|(i, v)| Point {
                doc: i as u32,
                vector: v,
            })
            .collect();
        Hnsw::build(points, dims, Similarity::Cosine)
    }

    /// What an exhaustive search would have returned: the ground truth.
    fn brute(vectors: &[Vec<f32>], query: &[f32], k: usize) -> Vec<u32> {
        let mut all: Vec<(u32, f32)> = vectors
            .iter()
            .enumerate()
            .map(|(i, v)| (i as u32, Similarity::Cosine.score(v, query)))
            .collect();
        all.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        all.into_iter().take(k).map(|(i, _)| i).collect()
    }

    /// Fraction of the true nearest that the graph found, over many queries.
    fn recall_at(n: usize, dims: usize, k: usize, ef: usize) -> f64 {
        let vectors = corpus(n, dims);
        let queries = corpus(100, dims);
        let g = graph(&vectors, dims);

        let mut found = 0usize;
        let mut wanted = 0usize;
        for q in &queries {
            let truth = brute(&vectors, q, k);
            let got: Vec<u32> = g.search(q, k, ef).into_iter().map(|(d, _)| d).collect();
            found += truth.iter().filter(|t| got.contains(t)).count();
            wanted += truth.len();
        }
        found as f64 / wanted as f64
    }

    #[test]
    fn recall_is_high_enough_to_publish() {
        // The number that justifies the whole thing existing. If this drops,
        // the graph is returning wrong neighbours quickly, which is the
        // failure mode ADR 0004 says must never be invisible.
        let r = recall_at(2_000, 32, 10, 64);
        assert!(
            r >= 0.95,
            "recall@10 with ef=64 over 2000 vectors was {r:.3}, under the 0.95 this claims"
        );
    }

    #[test]
    fn a_wider_candidate_list_recalls_more() {
        // The one knob, and the direction it turns. If this does not hold,
        // `ef` is not doing what its documentation says and tuning it is
        // superstition.
        let narrow = recall_at(2_000, 32, 10, 16);
        let wide = recall_at(2_000, 32, 10, 128);
        assert!(
            wide >= narrow,
            "ef=128 recalled {wide:.3}, less than ef=16's {narrow:.3}"
        );
        assert!(
            wide >= 0.97,
            "ef=128 should be very close to exact: {wide:.3}"
        );
    }

    /// L2 is the measure quantisation treats worst, because unlike cosine it
    /// is not scale-invariant and so it feels the magnitude error as well as
    /// the direction error. The mapping offers it, so it is measured rather
    /// than assumed.
    ///
    /// The ground truth here is full-precision L2 over the original vectors,
    /// not over the reconstructed ones -- measuring against the quantised
    /// answer would be measuring the graph against its own mistake.
    #[test]
    fn an_l2_graph_finds_the_full_precision_neighbours() {
        let (n, dims, k, ef) = (2_000usize, 32usize, 10usize, 64usize);
        let vectors = corpus(n, dims);
        let queries = corpus(50, dims);
        let points: Vec<Point<'_>> = vectors
            .iter()
            .enumerate()
            .map(|(i, v)| Point {
                doc: i as u32,
                vector: v,
            })
            .collect();
        let g = Hnsw::build(points, dims, Similarity::L2);

        let mut found = 0usize;
        for q in &queries {
            let mut all: Vec<(u32, f32)> = vectors
                .iter()
                .enumerate()
                .map(|(i, v)| (i as u32, Similarity::L2.score(v, q)))
                .collect();
            all.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let truth: Vec<u32> = all.into_iter().take(k).map(|(i, _)| i).collect();
            let got: Vec<u32> = g.search(q, k, ef).into_iter().map(|(d, _)| d).collect();
            found += truth.iter().filter(|t| got.contains(t)).count();
        }
        let recall = found as f64 / (queries.len() * k) as f64;
        assert!(
            recall >= 0.90,
            "L2 recall@{k} at ef={ef} was {recall:.3}; quantisation costs L2 \
             more than cosine and this is where that would show"
        );
    }

    /// The memory claim, asserted rather than only printed.
    ///
    /// Issue #43 argues the whole feature from bytes a vector, so a change
    /// that quietly put `f32` back -- or added a per-dimension scale table
    /// per node -- should fail a test rather than be noticed in a sizing
    /// document six months later.
    #[test]
    fn a_saved_graph_costs_about_one_byte_a_dimension() {
        let (n, dims) = (1_200usize, 256usize);
        let g = a_graph(n, dims);
        let mut buf = Vec::new();
        g.write_to(&mut buf).expect("writes");
        let per_vector = buf.len() as f64 / n as f64;
        // One byte a dimension, four for the scale, and the edges -- which
        // the published table puts at about 167 bytes a node and which do
        // not depend on the dimension at all.
        assert!(
            per_vector < (dims + 4 + 220) as f64,
            "{per_vector:.0} bytes a vector at {dims} dimensions; \
             f32 would be about {}",
            dims * 4 + 170
        );
        assert!(
            per_vector > dims as f64,
            "{per_vector:.0} bytes a vector is below one byte a dimension, \
             which means the codes are not all there"
        );
    }

    #[test]
    fn the_same_points_build_the_same_graph_whatever_order_they_arrive_in() {
        // The condition ADR 0004 set that ruled out the obvious crate. A
        // recall figure measured today has to mean something tomorrow, and
        // it cannot if the graph depends on insertion order.
        let dims = 16;
        let vectors = corpus(500, dims);
        let forward = graph(&vectors, dims);

        let mut shuffled: Vec<(usize, &Vec<f32>)> = vectors.iter().enumerate().collect();
        shuffled.reverse();
        let points: Vec<Point<'_>> = shuffled
            .iter()
            .map(|(i, v)| Point {
                doc: *i as u32,
                vector: v,
            })
            .collect();
        let backward = Hnsw::build(points, dims, Similarity::Cosine);

        assert_eq!(forward.layers.len(), backward.layers.len(), "same height");
        assert_eq!(forward.entry, backward.entry, "same entry point");
        for (l, (a, b)) in forward.layers.iter().zip(&backward.layers).enumerate() {
            assert_eq!(a, b, "layer {l} differs between build orders");
        }

        // And the searches agree, which is what anybody actually cares about.
        for q in corpus(20, dims) {
            assert_eq!(
                forward.search(&q, 10, 64),
                backward.search(&q, 10, 64),
                "the two graphs answered differently"
            );
        }
    }

    #[test]
    fn every_node_is_reachable_from_the_entry_point() {
        // A disconnected graph still answers, and answers badly, and nothing
        // about the answer says so. Recall would catch a big break; this
        // catches a small one.
        let dims = 8;
        let vectors = corpus(1_000, dims);
        let g = graph(&vectors, dims);

        let mut seen = vec![false; g.len()];
        let mut stack = vec![g.entry.expect("an entry point") as usize];
        seen[stack[0]] = true;
        while let Some(node) = stack.pop() {
            for layer in &g.layers {
                for &nb in &layer[node] {
                    if !seen[nb as usize] {
                        seen[nb as usize] = true;
                        stack.push(nb as usize);
                    }
                }
            }
        }
        let stranded = seen.iter().filter(|s| !**s).count();
        assert_eq!(stranded, 0, "{stranded} of {} nodes unreachable", g.len());
    }

    #[test]
    fn k_larger_than_the_corpus_returns_the_corpus() {
        let dims = 4;
        let vectors = corpus(20, dims);
        let g = graph(&vectors, dims);
        let got = g.search(&vectors[0], 100, 200);
        assert_eq!(got.len(), 20, "asked for more than there are");
    }

    #[test]
    fn a_vector_in_the_corpus_finds_itself_first() {
        let dims = 12;
        let vectors = corpus(800, dims);
        let g = graph(&vectors, dims);
        let mut misses = 0;
        for (i, v) in vectors.iter().enumerate().take(100) {
            let got = g.search(v, 1, 64);
            if got.first().map(|(d, _)| *d) != Some(i as u32) {
                misses += 1;
            }
        }
        assert!(
            misses <= 1,
            "{misses} of 100 vectors did not find themselves"
        );
    }

    #[test]
    fn an_empty_graph_answers_empty_rather_than_panicking() {
        let g = Hnsw::build(Vec::new(), 4, Similarity::Cosine);
        assert!(g.is_empty());
        assert!(g.search(&[0.0, 0.0, 0.0, 0.0], 10, 64).is_empty());
    }

    #[test]
    fn levels_are_distributed_the_way_the_paper_expects() {
        // Each layer up should hold roughly 1/M of the one below. Wrong here
        // and the graph is either a flat list or a tower of singletons, both
        // of which still work and neither of which is fast.
        let mut counts = std::collections::BTreeMap::new();
        for doc in 0..100_000u32 {
            *counts.entry(level_of(doc)).or_insert(0usize) += 1;
        }
        let at_zero = counts[&0] as f64 / 100_000.0;
        assert!(
            (0.90..0.96).contains(&at_zero),
            "level 0 held {at_zero:.3} of nodes, expected about 0.94"
        );
        assert!(counts.len() >= 4, "only {} levels appeared", counts.len());
    }

    // --- persistence --------------------------------------------------------

    /// Build a small graph with a fixed seed, for the persistence tests.
    fn a_graph(n: usize, dims: usize) -> Hnsw {
        let mut state = 0x5EEDu64;
        let mut next = || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((state >> 33) as f32 / u32::MAX as f32) - 0.5
        };
        let vectors: Vec<Vec<f32>> = (0..n)
            .map(|_| (0..dims).map(|_| next()).collect())
            .collect();
        let points: Vec<Point<'_>> = vectors
            .iter()
            .enumerate()
            .map(|(i, v)| Point {
                doc: i as u32,
                vector: v,
            })
            .collect();
        Hnsw::build(points, dims, Similarity::Cosine)
    }

    /// The property that matters. A graph read back is not merely the same
    /// bytes: it has to answer the same question the same way, or persisting
    /// it has changed the search results, which is worse than not persisting
    /// it at all.
    #[test]
    fn a_loaded_graph_answers_exactly_as_the_built_one_did() {
        let g = a_graph(1_200, 16);
        let mut buf = Vec::new();
        g.write_to(&mut buf).expect("writes");
        let back = Hnsw::read_from(&mut buf.as_slice()).expect("reads");

        assert_eq!(g.len(), back.len(), "same node count");

        let mut state = 0xC0FFEEu64;
        let mut next = || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((state >> 33) as f32 / u32::MAX as f32) - 0.5
        };
        for _ in 0..25 {
            let q: Vec<f32> = (0..16).map(|_| next()).collect();
            for &ef in &[16usize, 64] {
                let a = g.search(&q, 10, ef);
                let b = back.search(&q, 10, ef);
                assert_eq!(
                    a.iter().map(|(d, _)| *d).collect::<Vec<_>>(),
                    b.iter().map(|(d, _)| *d).collect::<Vec<_>>(),
                    "same neighbours, same order, at ef={ef}"
                );
                for ((_, x), (_, y)) in a.iter().zip(&b) {
                    assert_eq!(
                        x.to_bits(),
                        y.to_bits(),
                        "identical distances, not merely close"
                    );
                }
            }
        }
    }

    #[test]
    fn a_graph_round_trips_through_a_file() {
        let g = a_graph(1_100, 8);
        let dir = std::env::temp_dir().join(format!("wagon-hnsw-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("graph.hnsw");
        g.save(&path).expect("saves");
        let back = Hnsw::load(&path).expect("loads");
        assert_eq!(g.len(), back.len());
        let q = vec![0.1f32; 8];
        assert_eq!(
            g.search(&q, 5, 32)
                .iter()
                .map(|(d, _)| *d)
                .collect::<Vec<_>>(),
            back.search(&q, 5, 32)
                .iter()
                .map(|(d, _)| *d)
                .collect::<Vec<_>>(),
        );
        let _ = std::fs::remove_file(&path);
    }

    /// A file that is not a graph is refused at the header, not decoded into
    /// something that answers wrongly.
    #[test]
    fn something_that_is_not_a_graph_is_refused() {
        let mut junk = b"NOTAGRPH\x01\x00\x00\x00rest".to_vec();
        // The Ok side is never formatted: deriving Debug on a graph would
        // print every vector and every edge on a failure.
        match Hnsw::read_from(&mut junk.as_slice()) {
            Err(HnswIoError::BadMagic { .. }) => {}
            Err(e) => panic!("expected BadMagic, got {e}"),
            Ok(_) => panic!("expected BadMagic, got a graph"),
        }
        junk.clear();
        // Right magic, a version this build does not know.
        let mut future = HNSW_MAGIC.to_vec();
        future.extend_from_slice(&99u32.to_le_bytes());
        future.extend_from_slice(b"whatever");
        match Hnsw::read_from(&mut future.as_slice()) {
            Err(HnswIoError::BadVersion {
                found: 99,
                supported: HNSW_FORMAT_VERSION,
            }) => {}
            Err(e) => panic!("expected BadVersion, got {e}"),
            Ok(_) => panic!("expected BadVersion, got a graph"),
        }
    }

    /// The version bump that quantisation required, tested as the thing it
    /// actually guards: a graph written by the *previous* release.
    ///
    /// Version 1 held `data: Vec<f32>` where version 2 holds `codes:
    /// Vec<i8>` then `scales: Vec<f32>`. Bincode has no field names and no
    /// type tags, so it would read the same leading length word and then
    /// take a quarter of the bytes it should -- which does not reliably
    /// fail. It produces a graph whose vectors are the bit patterns of other
    /// vectors, and every neighbour it returns is wrong.
    ///
    /// Checking a hand-rolled version-99 header, which is what the suite did
    /// before, proves the comparison runs. It does not prove the number was
    /// ever raised. This does: drop the bump and it fails.
    #[test]
    fn a_graph_from_the_f32_release_is_refused_rather_than_misread() {
        // A version-1 payload, laid out exactly as the old struct
        // serialised: data (len + f32s), dims, docs, layers, entry,
        // similarity. The values are plausible, so nothing but the version
        // number stands between this and a decode.
        #[derive(serde::Serialize)]
        struct V1 {
            data: Vec<f32>,
            dims: usize,
            docs: Vec<u32>,
            layers: Vec<Vec<Vec<u32>>>,
            entry: Option<u32>,
            similarity: Similarity,
        }
        let old = V1 {
            data: vec![0.25, -0.5, 0.75, 1.0, 0.0, -1.0],
            dims: 3,
            docs: vec![0, 1],
            layers: vec![vec![vec![1], vec![0]]],
            entry: Some(0),
            similarity: Similarity::Cosine,
        };
        let mut file = HNSW_MAGIC.to_vec();
        file.extend_from_slice(&1u32.to_le_bytes());
        bincode::serialize_into(&mut file, &old).expect("serialise the old layout");

        match Hnsw::read_from(&mut file.as_slice()) {
            Err(HnswIoError::BadVersion { found: 1, .. }) => {}
            Err(e) => panic!("expected BadVersion for a version-1 file, got {e}"),
            Ok(g) => panic!(
                "a version-1 f32 graph decoded as {} quantised nodes; every \
                 distance it measures is nonsense",
                g.len()
            ),
        }
    }

    /// Truncation is a real failure mode: a half-written file must not decode
    /// into a graph that is merely smaller.
    #[test]
    fn a_truncated_graph_is_an_error_not_a_smaller_graph() {
        let g = a_graph(1_050, 8);
        let mut buf = Vec::new();
        g.write_to(&mut buf).expect("writes");
        buf.truncate(buf.len() / 2);
        assert!(
            Hnsw::read_from(&mut buf.as_slice()).is_err(),
            "half a graph must not read as a whole one"
        );
    }

    /// Not an assertion so much as a measurement, printed with --nocapture.
    /// Issue #43 argues quantisation from a 3 KB/vector figure; this is what
    /// the graph adds on top of the vectors themselves.
    #[test]
    #[ignore = "measurement, run with --ignored --nocapture"]
    fn what_a_saved_graph_costs() {
        for &(n, dims) in &[(5_000usize, 64usize), (5_000, 768), (20_000, 64)] {
            let g = a_graph(n, dims);
            let mut buf = Vec::new();
            g.write_to(&mut buf).expect("writes");
            // The comparison is against the `f32` the fast field still
            // holds, not against the codes: what the graph saves is measured
            // against what a vector costs the index, which is `f32`.
            let vectors = n * dims * 4;
            let file_kb = buf.len() / 1024;
            let vec_kb = vectors / 1024;
            let codes = n * (dims + 4);
            let edges = (buf.len() - codes) as f64 / n as f64;
            println!(
                "  n={n} dims={dims} file={file_kb} KB f32-vectors={vec_kb} KB \
                 per-vector={:.0} B edges={edges:.0} B f32-would-be={:.0} B",
                buf.len() as f64 / n as f64,
                (dims * 4) as f64 + edges
            );
        }
    }
}
