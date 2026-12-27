//! Recall beside latency, **through the query path that ships**.
//!
//! `hnsw_recall.rs` measures the graph on its own: vectors in a `Vec`, a
//! `search` call, a brute-force loop. That is the right way to measure a data
//! structure and the wrong way to measure a feature. What a user gets is a
//! `knn` clause against a Tantivy segment, with the fast-field read, the
//! over-fetch for deleted documents, the candidate heap and the collector in
//! the way -- and the baseline it has to beat is the exhaustive scan on that
//! same segment, not a loop over an array.
//!
//! So this runs the real clause twice over the real index: once with the
//! graph, once with the context's graphs set to `None`, which is the
//! exhaustive path and the exact answer. The numbers it prints are the ones
//! in `docs/vector-search.md`.
//!
//! ```text
//! cargo test -p wagon-query --release --test knn_measure \
//!     -- --ignored --nocapture --test-threads=1
//! ```
//!
//! **`--test-threads=1` is not optional.** Every function here times a
//! query, and cargo runs test functions concurrently by default: two of
//! these on one machine inflate each other's latency and the published
//! speedup comes out wrong in both directions at once. The first run of this
//! file was made that way and its numbers were discarded.
//!
//! `#[ignore]`d because it takes minutes, not because it is optional: ADR
//! 0004 requires these figures published, and they come from here.

use std::time::Instant;

use tantivy::collector::TopDocs;
use wagon_core::query::Query;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema, Similarity};
use wagon_core::{Document, Value};
use wagon_index::{IndexOptions, WagonIndex};
use wagon_query::{compile, QueryCtx};

const K: usize = 10;
const QUERIES: usize = 200;

/// The rescoring the shipping clause does unless something turns it off.
/// Spelled out here so that a table measured with it says so.
const DEFAULT: Option<usize> = Some(wagon_query::knn::DEFAULT_RESCORE);

fn rng(seed: u64) -> impl FnMut() -> f32 {
    let mut state = seed | 1;
    move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        ((state >> 11) as f64 / (1u64 << 53) as f64) as f32 - 0.5
    }
}

fn unit(v: Vec<f32>) -> Vec<f32> {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-9);
    v.into_iter().map(|x| x / norm).collect()
}

fn uniform(n: usize, dims: usize, seed: u64) -> Vec<Vec<f32>> {
    let mut next = rng(seed);
    (0..n)
        .map(|_| unit((0..dims).map(|_| next()).collect()))
        .collect()
}

/// Vectors in clusters: an intrinsic dimension far below the ambient one,
/// which is what a real embedding corpus looks like and what uniform noise
/// deliberately is not.
fn clustered(n: usize, dims: usize, clusters: usize, seed: u64) -> Vec<Vec<f32>> {
    scattered(n, dims, clusters, seed, 0.25)
}

/// Clusters whose tightness does not dissolve as the dimension grows.
///
/// `clustered` adds the same per-dimension noise whatever the dimension, so
/// the noise *vector* grows as `sqrt(dims)` against a unit centre: at 64
/// dimensions it is 0.58 of the centre and at 768 it is 2.0, which is not a
/// cluster at all. That is why the plain 768-dimension rows look like the
/// uniform ones -- there is no structure left in them to find, and both the
/// graph and the quantiser are being measured on a corpus with no answer.
///
/// Scaling the noise by `sqrt(64 / dims)` holds the geometry fixed, so this
/// is *the same corpus shape* at every dimension and is identical to
/// `clustered` at 64. A real embedding corpus is far closer to this than to
/// uniform noise: the whole reason an embedding is useful is that it puts
/// similar things near each other, and that property does not weaken as the
/// model gets wider.
fn tight(n: usize, dims: usize, clusters: usize, seed: u64) -> Vec<Vec<f32>> {
    scattered(n, dims, clusters, seed, 0.25 * (64.0 / dims as f32).sqrt())
}

fn scattered(n: usize, dims: usize, clusters: usize, seed: u64, spread: f32) -> Vec<Vec<f32>> {
    let centres = uniform(clusters, dims, seed);
    let mut next = rng(seed.wrapping_mul(6_364_136_223_846_793_005));
    (0..n)
        .map(|i| {
            let c = &centres[i % clusters];
            unit(c.iter().map(|x| x + next() * spread).collect())
        })
        .collect()
}

fn schema(dims: usize) -> IndexSchema {
    IndexSchema {
        streaming: None,
        analyzers: Vec::new(),
        name: "measure".into(),
        id_field: "id".into(),
        fields: vec![
            FieldDef {
                name: "id".into(),
                ftype: FieldType::Keyword { lowercase: false },
                stored: true,
                indexed: true,
                fast: true,
                multi: false,
            },
            FieldDef {
                name: "emb".into(),
                ftype: FieldType::DenseVector {
                    dims,
                    similarity: Similarity::Cosine,
                },
                stored: false,
                indexed: true,
                fast: true,
                multi: false,
            },
        ],
        counters: Vec::new(),
        commit_interval_ms: 0,
        shards: 1,
        routing_field: None,
        shard_nodes: None,
        placement_version: 0,
    }
}

struct Built {
    _dir: tempfile::TempDir,
    index: WagonIndex,
    /// Bytes the graph takes on disk, beside the segment it belongs to.
    graph_bytes: u64,
    build_ms: f64,
    /// How many segments got a graph.
    ///
    /// Printed because it explains a result that is otherwise mysterious:
    /// the full-precision rescoring pass raises recall even at a multiplier
    /// of 1, where it reorders no candidate set at all. It cannot be
    /// reordering *within* a segment -- the same `k` come back either way --
    /// so the gain has to be at the collector, which merges several
    /// segments' top-`k` lists **by score**. A quantised score is the wrong
    /// number to merge on. One segment here and that explanation is wrong.
    segments: usize,
}

fn build(vectors: &[Vec<f32>], dims: usize) -> Built {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("index");
    let index = WagonIndex::open_with(
        &path,
        schema(dims),
        IndexOptions {
            writer_heap_bytes: 200_000_000,
            writer_threads: 1,
            tokenizers: None,
            background_commit: false,
            // Built by hand below, so the build time is a number this
            // measurement owns rather than one it races.
            background_vector_graphs: false,
            search_threads: 1,
            // These assertions are about the graph, not about recovery;
            // the durable commit is what the rest of the suite assumes.
            durability: wagon_index::Durability::EveryCommit,
        },
    )
    .expect("open");
    for (i, v) in vectors.iter().enumerate() {
        let doc = Document::new(format!("d{i:07}")).with(
            "emb",
            Value::Arr(v.iter().map(|x| Value::F64(*x as f64)).collect()),
        );
        index.index_doc(&doc).expect("index");
    }
    index.commit().expect("commit");

    let started = Instant::now();
    let built = index.build_vector_graphs();
    let build_ms = started.elapsed().as_secs_f64() * 1e3;
    assert!(
        built > 0,
        "no graph was built; the measurement is meaningless"
    );

    let graph_bytes = std::fs::read_dir(path.join("hnsw"))
        .expect("graph dir")
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum();

    Built {
        _dir: dir,
        index,
        graph_bytes,
        build_ms,
        segments: built,
    }
}

/// Top-`K` document ids for one query, through the compiled clause.
///
/// `rescore` is the over-fetch multiplier for the full-precision pass, or
/// `None` for the quantised graph's own order -- the two halves of the
/// comparison `what_quantisation_costs` publishes.
fn ask(
    index: &WagonIndex,
    query: &[f32],
    num_candidates: Option<usize>,
    graphs: bool,
    rescore: Option<usize>,
) -> Vec<tantivy::DocAddress> {
    let reader = index.reader();
    let ctx = QueryCtx::from_reader(&reader).with_rescore(rescore);
    let ctx = if graphs { ctx } else { ctx.with_graphs(None) };
    let compiled = compile(
        &Query::Knn {
            field: "emb".into(),
            vector: query.to_vec(),
            k: K,
            num_candidates,
        },
        &ctx,
    )
    .expect("compile");
    reader
        .searcher()
        .search(&compiled, &TopDocs::with_limit(K).order_by_score())
        .expect("search")
        .into_iter()
        .map(|(_, addr)| addr)
        .collect()
}

fn measure(label: &str, vectors: Vec<Vec<f32>>, queries: Vec<Vec<f32>>, dims: usize) {
    let n = vectors.len();
    let built = build(&vectors, dims);
    let index = &built.index;

    // The oracle, once. It does not depend on `ef`, and recomputing it inside
    // the loop would triple the wall clock for an identical answer.
    let start = Instant::now();
    let truth: Vec<Vec<tantivy::DocAddress>> = queries
        .iter()
        .map(|q| ask(index, q, None, false, DEFAULT))
        .collect();
    let scan_us = start.elapsed().as_secs_f64() * 1e6 / queries.len() as f64;

    println!("\n  {label}: {n} vectors of {dims}");
    println!(
        "    {} graph(s) built in {:.0} ms ({:.0} vectors/sec), {} on disk, \
         {:.0} bytes a vector against {} as f32",
        built.segments,
        built.build_ms,
        n as f64 / (built.build_ms / 1e3),
        human(built.graph_bytes),
        built.graph_bytes as f64 / n as f64,
        dims * 4
    );
    // The similarity profile, because it is what explains the recall column
    // and the explanation was previously asserted rather than printed. A
    // corpus whose 10th and 1000th neighbours are nearly as close as each
    // other has nothing for a graph to navigate towards, and no index can
    // invent a gradient that is not there.
    let mut all: Vec<f32> = vectors
        .iter()
        .map(|v| Similarity::Cosine.score(v, &queries[0]))
        .collect();
    all.sort_by(|a, b| b.total_cmp(a));
    println!(
        "    similarity to one query: 1st {:.3}, 10th {:.3}, 1000th {:.3}, median {:.3}",
        all[0],
        all[9],
        all[999],
        all[n / 2]
    );

    println!("      ef   recall@{K}    graph       scan    speedup");
    // 1024 is in the sweep to answer one question and not because anyone
    // should run it: does a wide enough search find the exact answer? If it
    // does, the graph is correct and merely needs looking at harder; if it
    // does not, the graph has edges missing and no `ef` will save it.
    for &ef in &[32usize, 64, 128, 256, 1024] {
        let start = Instant::now();
        let mut found = 0usize;
        for (q, want) in queries.iter().zip(&truth) {
            let got = ask(index, q, Some(ef), true, DEFAULT);
            found += want.iter().filter(|t| got.contains(t)).count();
        }
        let graph_us = start.elapsed().as_secs_f64() * 1e6 / queries.len() as f64;
        let recall = found as f64 / (queries.len() * K) as f64;
        println!(
            "     {ef:>3}      {recall:.3}  {graph_us:>7.0}us  {scan_us:>7.0}us    {:>5.1}x",
            scan_us / graph_us.max(1e-9)
        );
    }
}

fn human(bytes: u64) -> String {
    if bytes >= 1 << 20 {
        format!("{:.1} MB", bytes as f64 / (1u64 << 20) as f64)
    } else {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    }
}

#[test]
#[ignore = "a measurement; run with --release --ignored --nocapture"]
fn recall_and_latency_through_the_query_path() {
    println!();
    println!("  Recall of the HNSW path against the exhaustive path on the same");
    println!("  index, both through the compiled `knn` clause. k={K}, {QUERIES} queries.");

    measure(
        "clustered",
        clustered(50_000, 64, 200, 0x243F),
        clustered(QUERIES, 64, 200, 0x9999),
        64,
    );
    measure(
        "uniform",
        uniform(50_000, 64, 0x243F_6A88_85A3_08D3),
        uniform(QUERIES, 64, 0x1357_9BDF_2468_ACE0),
        64,
    );
    measure(
        "clustered",
        clustered(50_000, 256, 200, 0x243F),
        clustered(QUERIES, 256, 200, 0x9999),
        256,
    );
    measure(
        "uniform",
        uniform(50_000, 256, 0x243F_6A88_85A3_08D3),
        uniform(QUERIES, 256, 0x1357_9BDF_2468_ACE0),
        256,
    );
    // 768 is the dimension issue #43 argues from and the one a real
    // sentence-embedding model emits. Every figure above it is a toy next to
    // it, and the memory argument for quantisation only bites here.
    measure(
        "clustered",
        clustered(50_000, 768, 200, 0x243F),
        clustered(QUERIES, 768, 200, 0x9999),
        768,
    );
    measure(
        "uniform",
        uniform(50_000, 768, 0x243F_6A88_85A3_08D3),
        uniform(QUERIES, 768, 0x1357_9BDF_2468_ACE0),
        768,
    );
    println!();
}

/// What deleting documents does to the approximate path.
///
/// The graph is built once and never updated, so deletes accumulate against
/// it. The query path over-fetches to cover them and gives up on the graph
/// entirely once they would cost more than the scan -- these are the numbers
/// that say where that line is.
#[test]
#[ignore = "a measurement; run with --release --ignored --nocapture"]
fn what_deletes_cost_the_graph() {
    let dims = 64;
    let n = 20_000;
    let vectors = clustered(n, dims, 200, 0x243F);
    let queries = clustered(50, dims, 200, 0x9999);
    let built = build(&vectors, dims);
    let index = &built.index;

    println!("\n  {n} vectors of {dims}, deleting as we go. k={K}");
    println!("    deleted   recall@{K}    graph       scan   path");
    let mut deleted = 0usize;
    for &target in &[0usize, 1_000, 5_000, 10_000, 12_000] {
        while deleted < target {
            index
                .delete_doc(&wagon_core::DocId::from(format!("d{deleted:07}").as_str()))
                .expect("delete");
            deleted += 1;
        }
        index.commit().expect("commit");

        let start = Instant::now();
        let truth: Vec<Vec<tantivy::DocAddress>> = queries
            .iter()
            .map(|q| ask(index, q, None, false, DEFAULT))
            .collect();
        let scan_us = start.elapsed().as_secs_f64() * 1e6 / queries.len() as f64;

        let start = Instant::now();
        let mut found = 0usize;
        for (q, want) in queries.iter().zip(&truth) {
            let got = ask(index, q, None, true, DEFAULT);
            found += want.iter().filter(|t| got.contains(t)).count();
        }
        let graph_us = start.elapsed().as_secs_f64() * 1e6 / queries.len() as f64;
        // Over half the graph dead means the over-fetch would walk more of it
        // than the scan walks of the segment, and the clause stops using it.
        let path = if graph_us > scan_us * 0.8 {
            "scan"
        } else {
            "graph"
        };
        println!(
            "    {target:>7}      {:.3}  {graph_us:>7.0}us  {scan_us:>7.0}us   {path}",
            found as f64 / (queries.len() * K) as f64
        );
    }
    println!();
}

/// Where the graph starts paying for itself.
///
/// `MIN_NODES_FOR_GRAPH` says a segment under 1,000 vectors is not worth a
/// graph, on the reasoning that walking every vector beats walking a graph
/// over them. That reasoning is right and the figure was a guess. This is the
/// measurement it needed: the same query through both paths as the segment
/// grows, so the floor can be argued from a number.
#[test]
#[ignore = "a measurement; run with --release --ignored --nocapture"]
fn where_the_graph_starts_beating_the_scan() {
    println!("\n  Graph against scan as a segment grows. k={K}, ef=128, 200 queries.");
    for &dims in &[64usize, 256] {
        println!("\n    {dims} dimensions");
        println!("     vectors    graph       scan   speedup   recall@{K}");
        for &n in &[1_000usize, 2_000, 5_000, 10_000, 20_000, 50_000] {
            let vectors = clustered(n, dims, 200, 0x243F);
            let queries = clustered(QUERIES, dims, 200, 0x9999);
            let built = build(&vectors, dims);
            let index = &built.index;

            let start = Instant::now();
            let truth: Vec<Vec<tantivy::DocAddress>> = queries
                .iter()
                .map(|q| ask(index, q, None, false, DEFAULT))
                .collect();
            let scan_us = start.elapsed().as_secs_f64() * 1e6 / queries.len() as f64;

            let start = Instant::now();
            let mut found = 0usize;
            for (q, want) in queries.iter().zip(&truth) {
                let got = ask(index, q, Some(128), true, DEFAULT);
                found += want.iter().filter(|t| got.contains(t)).count();
            }
            let graph_us = start.elapsed().as_secs_f64() * 1e6 / queries.len() as f64;
            println!(
                "     {n:>7}  {graph_us:>7.0}us  {scan_us:>7.0}us    {:>5.1}x       {:.3}",
                scan_us / graph_us.max(1e-9),
                found as f64 / (queries.len() * K) as f64
            );
        }
    }
    println!();
}

/// What `i8` quantisation costs, and what rescoring buys back.
///
/// Issue #43 argues that an `f32` vector is unaffordable at scale and that
/// `i8` is what fixes it. The number that decides whether that trade is any
/// good is **recall of the quantised graph against the `f32` exhaustive
/// oracle** -- not against the `f32` graph, which would hide a loss the two
/// of them share. So the oracle here is the scan, exactly as everywhere else
/// on this page, and the only thing that changed under it is what the graph
/// stores.
///
/// The rows:
///
/// - `quantised` -- the graph's own order and its own scores. No fast-field
///   read at all, which is the cheapest thing this feature can do.
/// - `rescored Nx` -- `N * k` candidates from the same graph, reordered
///   against the full-precision vectors. The graph search is identical;
///   what changes is how many of its candidates get looked at properly.
///
/// 768 is in here because it is the dimension issue #43 names and the one
/// where the saving is nearly all of the file. 64 is in here because it is
/// the dimension where quantisation is worst-placed to win -- the edges are
/// already most of the cost -- and publishing only the flattering end of
/// that range would make this a sales document.
#[test]
#[ignore = "a measurement; run with --release --ignored --nocapture"]
fn what_quantisation_costs() {
    println!();
    println!("  The quantised graph against the f32 exhaustive oracle, both");
    println!("  through the compiled `knn` clause. k={K}, {QUERIES} queries, ef=128.");

    for (label, dims, vectors, queries) in [
        (
            "clustered",
            64usize,
            clustered(50_000, 64, 200, 0x243F),
            clustered(QUERIES, 64, 200, 0x9999),
        ),
        (
            "clustered",
            768,
            clustered(50_000, 768, 200, 0x243F),
            clustered(QUERIES, 768, 200, 0x9999),
        ),
        (
            "tight",
            768,
            tight(50_000, 768, 200, 0x243F),
            tight(QUERIES, 768, 200, 0x9999),
        ),
    ] {
        let n = vectors.len();
        let built = build(&vectors, dims);
        let index = &built.index;

        let start = Instant::now();
        let truth: Vec<Vec<tantivy::DocAddress>> = queries
            .iter()
            .map(|q| ask(index, q, None, false, None))
            .collect();
        let scan_us = start.elapsed().as_secs_f64() * 1e6 / queries.len() as f64;

        println!("\n  {label}: {n} vectors of {dims}");
        println!(
            "    {} graph(s) built in {:.0} ms ({:.0} vectors/sec), {} on disk, \
             {:.0} bytes a vector against {} as f32",
            built.segments,
            built.build_ms,
            n as f64 / (built.build_ms / 1e3),
            human(built.graph_bytes),
            built.graph_bytes as f64 / n as f64,
            dims * 4
        );
        println!("      pass          recall@{K}    graph       scan    speedup");

        for (name, rescore) in [
            ("quantised", None),
            ("rescored 1x", Some(1usize)),
            ("rescored 3x", Some(3)),
            ("rescored 10x", Some(10)),
        ] {
            let start = Instant::now();
            let mut found = 0usize;
            for (q, want) in queries.iter().zip(&truth) {
                let got = ask(index, q, Some(128), true, rescore);
                found += want.iter().filter(|t| got.contains(t)).count();
            }
            let graph_us = start.elapsed().as_secs_f64() * 1e6 / queries.len() as f64;
            let recall = found as f64 / (queries.len() * K) as f64;
            println!(
                "      {name:<13}    {recall:.3}  {graph_us:>7.0}us  {scan_us:>7.0}us    {:>5.1}x",
                scan_us / graph_us.max(1e-9)
            );
        }
    }
    println!();
}
