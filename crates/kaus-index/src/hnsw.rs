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
//! **Why this is in `kaus-index` and not `kaus-query`.** It started in the
//! query crate, which is where it is used; it has to be here because it is
//! also *built* here, when a commit seals a segment, and `kaus-query`
//! depends on `kaus-index` rather than the other way round. `kaus-query`
//! re-exports it, so `kaus_query::hnsw` -- the path the recall suite and the
//! documentation both name -- still resolves.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};

use kaus_core::schema::Similarity;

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

/// An immutable graph over one segment's vectors.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Hnsw {
    /// Flattened vectors, `dims` apart.
    data: Vec<f32>,
    dims: usize,
    /// `docs[i]` is the Tantivy doc id of node `i`.
    docs: Vec<u32>,
    /// `layers[l][i]` holds node `i`'s neighbours on layer `l`. A node that
    /// does not reach layer `l` has an empty slice there.
    layers: Vec<Vec<Vec<u32>>>,
    entry: Option<u32>,
    similarity: Similarity,
    /// `norms[i]` is the Euclidean length of node `i`'s vector.
    ///
    /// Derived, not stored: it is a pure function of `data`, so writing it
    /// would grow every graph file by 4 bytes a node to hold something the
    /// reader can recompute in one pass. `#[serde(skip)]` keeps the on-disk
    /// format exactly as it was, and `load` fills this in.
    ///
    /// It exists because cosine needs both operands' lengths, and computing
    /// them inside the distance function means recomputing the same two
    /// square roots millions of times during a build. See `distance`.
    #[serde(skip)]
    norms: Vec<f32>,
}

/// Euclidean length, summed in index order.
///
/// The order matters and is not pedantry: float addition is not
/// associative, and `Similarity::Cosine` accumulates `na` in exactly this
/// order while walking the vector. Summing differently here would shift
/// the last bits of some distances, which would change which of two nearly
/// tied neighbours wins, which would change the graph -- and reproducibility
/// is the property this index is built around.
fn norm_of(v: &[f32]) -> f32 {
    let mut n = 0.0f32;
    for x in v {
        n += x * x;
    }
    n.sqrt()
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
        let mut data = Vec::with_capacity(n * dims);
        let mut docs = Vec::with_capacity(n);
        for p in &points {
            data.extend_from_slice(p.vector);
            docs.push(p.doc);
        }

        let levels: Vec<usize> = docs.iter().map(|d| level_of(*d)).collect();
        let top = levels.iter().copied().max().unwrap_or(0);

        let norms: Vec<f32> = (0..n)
            .map(|i| norm_of(&data[i * dims..(i + 1) * dims]))
            .collect();
        let mut g = Hnsw {
            data,
            dims,
            docs,
            layers: vec![vec![Vec::new(); n]; top + 1],
            entry: None,
            similarity,
            norms,
        };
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

    fn vector(&self, i: usize) -> &[f32] {
        &self.data[i * self.dims..(i + 1) * self.dims]
    }

    /// Distance, so lower is nearer. The schema speaks in similarity, where
    /// higher is nearer, and every one of its measures is already in 0..1.
    /// Distance between two nodes.
    ///
    /// The cosine path is written out rather than deferred to
    /// `Similarity::score` because that function recomputes both operands'
    /// lengths on every call -- three passes over the vectors where one
    /// will do. During a build each node is compared against hundreds of
    /// others, so those square roots are most of the arithmetic.
    ///
    /// The result is bit-identical, not merely close: `norms[i]` is
    /// `na.sqrt()` from the same sum in the same order, so this computes
    /// the same expression on the same values. A test asserts that against
    /// `Similarity::score` directly, because "it should be the same" is how
    /// a graph quietly stops being reproducible.
    fn distance(&self, a: usize, b: usize) -> f32 {
        match self.similarity {
            Similarity::Cosine => {
                let denom = self.norms[a] * self.norms[b];
                if denom == 0.0 {
                    // A zero vector has no direction; score 0.0, distance 1.0.
                    return 1.0;
                }
                let (va, vb) = (self.vector(a), self.vector(b));
                let mut dot = 0.0f32;
                for (x, y) in va.iter().zip(vb) {
                    dot += x * y;
                }
                1.0 - (1.0 + dot / denom) / 2.0
            }
            _ => 1.0 - self.similarity.score(self.vector(a), self.vector(b)),
        }
    }

    /// Distance from a node to the query, given the query's precomputed
    /// length.
    ///
    /// The query's norm is the same for every node visited in a search, so
    /// it is computed once in `search` and passed down rather than
    /// recomputed at each of the hundreds of nodes a walk touches.
    fn distance_to(&self, i: usize, query: &[f32], qnorm: f32) -> f32 {
        match self.similarity {
            Similarity::Cosine if query.len() == self.dims => {
                let denom = self.norms[i] * qnorm;
                if denom == 0.0 {
                    return 1.0;
                }
                let v = self.vector(i);
                let mut dot = 0.0f32;
                for (x, y) in v.iter().zip(query) {
                    dot += x * y;
                }
                1.0 - (1.0 + dot / denom) / 2.0
            }
            _ => 1.0 - self.similarity.score(self.vector(i), query),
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
// The payload is bincode, as `kaus-counters` and `kaus-docstore` already do.
// Ahead of it sits a magic number and a format version, because bincode has
// neither: without them a file from a future layout is decoded as though it
// were this one, and the failure arrives later as a wrong answer rather than
// at the open as a refusal.
// ---------------------------------------------------------------------------

/// Marks a file as a Kaus HNSW graph. Checked on read.
const HNSW_MAGIC: &[u8; 8] = b"KAUSHNSW";

/// The on-disk layout's version. Raise it whenever `Hnsw`'s fields change in
/// a way that makes an older file decode wrongly rather than fail.
const HNSW_FORMAT_VERSION: u32 = 1;

/// What can go wrong reading or writing a graph.
#[derive(Debug, thiserror::Error)]
pub enum HnswIoError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("encoding: {0}")]
    Codec(#[from] bincode::Error),
    #[error(
        "not a Kaus HNSW graph: expected magic {expected:?}, found {found:?}. \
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
        // `norms` is `#[serde(skip)]`, so it comes back empty and every
        // distance would index out of bounds. Recompute it here, which is
        // one pass over the vectors and the reason the field is not written
        // to disk in the first place.
        g.rebuild_norms();
        Ok(g)
    }

    /// Recompute the derived norms. Called after deserialising.
    fn rebuild_norms(&mut self) {
        let n = self.docs.len();
        self.norms = (0..n)
            .map(|i| norm_of(&self.data[i * self.dims..(i + 1) * self.dims]))
            .collect();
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

    /// The precomputed-norm cosine path must equal `Similarity::score` to
    /// the last bit, not merely to within an epsilon.
    ///
    /// Approximately-equal would be a reasonable bar for a distance and the
    /// wrong one here. Two candidates at nearly the same distance are
    /// resolved by comparing those distances, so a one-bit difference can
    /// pick a different neighbour, which changes an edge, which changes the
    /// graph -- and a graph that differs between builds is the thing this
    /// index was written from scratch to avoid.
    #[test]
    fn the_fast_cosine_path_is_bit_identical_to_the_slow_one() {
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
        let g = Hnsw::build(points, dims, Similarity::Cosine);

        for a in 0..g.len() {
            for b in 0..g.len() {
                let fast = g.distance(a, b);
                let slow = 1.0 - Similarity::Cosine.score(g.vector(a), g.vector(b));
                assert_eq!(
                    fast.to_bits(),
                    slow.to_bits(),
                    "node {a} to {b}: fast {fast} != slow {slow}"
                );
            }
        }

        // And the query path, including a query that is not in the graph.
        let queries = corpus(20, dims);
        for q in &queries {
            let qnorm = norm_of(q);
            for i in 0..g.len() {
                let fast = g.distance_to(i, q, qnorm);
                let slow = 1.0 - Similarity::Cosine.score(g.vector(i), q);
                assert_eq!(fast.to_bits(), slow.to_bits(), "query path differs at {i}");
            }
        }
    }

    /// A zero vector has no direction. Both paths must agree that it is
    /// maximally far rather than one of them producing a NaN.
    #[test]
    fn a_zero_vector_is_handled_the_same_on_both_paths() {
        let dims = 8;
        let vectors = [vec![0.0f32; dims], vec![1.0f32; dims]];
        let points: Vec<Point<'_>> = vectors
            .iter()
            .enumerate()
            .map(|(i, v)| Point {
                doc: i as u32,
                vector: v,
            })
            .collect();
        let g = Hnsw::build(points, dims, Similarity::Cosine);
        for a in 0..2 {
            for b in 0..2 {
                let fast = g.distance(a, b);
                let slow = 1.0 - Similarity::Cosine.score(g.vector(a), g.vector(b));
                assert_eq!(fast.to_bits(), slow.to_bits());
                assert!(!fast.is_nan());
            }
        }
    }

    /// A graph read back from disk must answer identically. `norms` is not
    /// written, so this is what catches a `load` that forgets to rebuild it
    /// -- without this the field is empty and the first query panics.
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

        assert_eq!(back.norms.len(), g.norms.len(), "norms were not rebuilt");
        assert_eq!(back.norms, g.norms);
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
        let dir = std::env::temp_dir().join(format!("kaus-hnsw-{}", std::process::id()));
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
                supported: 1,
            }) => {}
            Err(e) => panic!("expected BadVersion, got {e}"),
            Ok(_) => panic!("expected BadVersion, got a graph"),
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
            let vectors = n * dims * 4;
            let file_kb = buf.len() / 1024;
            let vec_kb = vectors / 1024;
            let overhead = (buf.len() as f64 - vectors as f64) / vectors as f64 * 100.0;
            println!(
                "  n={n} dims={dims} file={file_kb} KB vectors={vec_kb} KB overhead={overhead:.1}%"
            );
        }
    }
}
