//! `knn` through the HNSW graph, and every way it is made to fall back.
//!
//! The thing worth testing here is not that a graph search works -- the graph
//! has its own tests. It is that **an index whose graph is missing, stale,
//! corrupt or out of date with its segment still answers correctly**. Those
//! are the cases where an approximate index stops being a speed-up and starts
//! being a wrong answer that looks like a right one, which is the failure ADR
//! 0004 exists to prevent.
//!
//! So nearly every test below compares against the exhaustive scan on the
//! same reader, and nearly every one of them breaks the graph first.

use tantivy::collector::TopDocs;
use wagon_core::query::Query;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema, Similarity};
use wagon_core::{Document, Value};
use wagon_index::hnsw::{Hnsw, Point};
use wagon_index::{IndexOptions, IndexReader, WagonIndex};
use wagon_query::{compile, QueryCtx};

const DIMS: usize = 8;

/// Comfortably over `MIN_NODES_FOR_GRAPH`, and small enough that a debug
/// build finishes the graph in a few seconds.
const DOCS: usize = 1_200;

fn rng(seed: u64) -> impl FnMut() -> f32 {
    let mut state = seed | 1;
    move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        ((state >> 11) as f64 / (1u64 << 53) as f64) as f32 - 0.5
    }
}

/// Unit vectors in clusters: an intrinsic dimension below the ambient one,
/// which is the shape a real embedding corpus has.
fn corpus(n: usize, seed: u64) -> Vec<Vec<f32>> {
    let mut next = rng(seed);
    let centres: Vec<Vec<f32>> = (0..16)
        .map(|_| (0..DIMS).map(|_| next()).collect())
        .collect();
    (0..n)
        .map(|i| {
            let c = &centres[i % centres.len()];
            let v: Vec<f32> = c.iter().map(|x| x + next() * 0.3).collect();
            let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-9);
            v.into_iter().map(|x| x / norm).collect()
        })
        .collect()
}

fn schema() -> IndexSchema {
    IndexSchema {
        streaming: None,
        analyzers: Vec::new(),
        name: "vectors".into(),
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
                    dims: DIMS,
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

struct Fixture {
    _dir: tempfile::TempDir,
    path: std::path::PathBuf,
    /// An `Option` only so that `reopen` can drop the old index before it
    /// opens the new one: Tantivy keeps a lockfile per directory and refuses
    /// a second writer rather than waiting for the first.
    index: Option<WagonIndex>,
}

fn options() -> IndexOptions {
    IndexOptions {
        writer_heap_bytes: 15_000_000,
        writer_threads: 1,
        tokenizers: None,
        // Both off: every test here needs to know exactly when a commit
        // happened and exactly when a graph did or did not exist. A
        // background build is by construction unfinished at an unknown
        // moment, which is the one thing these assertions cannot tolerate.
        background_commit: false,
        background_vector_graphs: false,
        search_threads: 1,
        // These assertions are about the graph, not about recovery;
        // the durable commit is what the rest of the suite assumes.
        durability: wagon_index::Durability::EveryCommit,
    }
}

impl Fixture {
    fn with_docs(n: usize) -> Fixture {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("index");
        let index = WagonIndex::open_with(&path, schema(), options()).expect("open");
        let vectors = corpus(n, 0x243F_6A88);
        for (i, v) in vectors.iter().enumerate() {
            let doc = Document::new(format!("d{i:05}")).with(
                "emb",
                Value::Arr(v.iter().map(|x| Value::F64(*x as f64)).collect()),
            );
            index.index_doc(&doc).expect("index");
        }
        index.commit().expect("commit");
        Fixture {
            _dir: dir,
            path,
            index: Some(index),
        }
    }

    /// Reopen from the same directory, which throws away the in-memory graph
    /// cache. A test that edits a graph file on disk has to do this or it is
    /// testing the cache rather than the file.
    fn reopen(&mut self) {
        self.index = None;
        self.index = Some(WagonIndex::open_with(&self.path, schema(), options()).expect("reopen"));
    }

    fn index(&self) -> &WagonIndex {
        self.index.as_ref().expect("an open index")
    }

    fn graph_dir(&self) -> std::path::PathBuf {
        self.path.join("hnsw")
    }

    fn graph_files(&self) -> Vec<std::path::PathBuf> {
        let Ok(entries) = std::fs::read_dir(self.graph_dir()) else {
            return Vec::new();
        };
        let mut files: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        files.sort();
        files
    }

    fn reader(&self) -> IndexReader {
        self.index().reader()
    }

    /// Top `k` ids for a query vector. `graphs` chooses the path: `true`
    /// routes through whatever graphs exist, `false` is the exhaustive
    /// oracle on the same reader and the same searcher.
    fn neighbours(&self, query: &[f32], k: usize, graphs: bool) -> Vec<String> {
        let reader = self.reader();
        let ctx = QueryCtx::from_reader(&reader);
        let ctx = if graphs { ctx } else { ctx.with_graphs(None) };
        let q = Query::Knn {
            field: "emb".into(),
            vector: query.to_vec(),
            k,
            num_candidates: None,
        };
        let compiled = compile(&q, &ctx).expect("compile");
        let searcher = reader.searcher();
        let top = searcher
            .search(&compiled, &TopDocs::with_limit(k).order_by_score())
            .expect("search");
        top.into_iter()
            .map(|(_, addr)| reader.document_at(addr).expect("document").id.to_string())
            .collect()
    }

    /// Top `k` ids *and the scores that came with them*, through whichever
    /// path `rescore` and `graphs` select.
    ///
    /// The scores are what the quantisation tests are about: two paths can
    /// return the same documents and disagree about how similar they are,
    /// and it is the score a `script_score` multiplies a counter by.
    fn scored(
        &self,
        query: &[f32],
        k: usize,
        graphs: bool,
        rescore: Option<usize>,
    ) -> Vec<(String, f32)> {
        let reader = self.reader();
        let ctx = QueryCtx::from_reader(&reader).with_rescore(rescore);
        let ctx = if graphs { ctx } else { ctx.with_graphs(None) };
        let q = Query::Knn {
            field: "emb".into(),
            vector: query.to_vec(),
            k,
            num_candidates: None,
        };
        let compiled = compile(&q, &ctx).expect("compile");
        let searcher = reader.searcher();
        searcher
            .search(&compiled, &TopDocs::with_limit(k).order_by_score())
            .expect("search")
            .into_iter()
            .map(|(score, addr)| {
                (
                    reader.document_at(addr).expect("document").id.to_string(),
                    score,
                )
            })
            .collect()
    }

    /// What `explain` says answered this document: the only outward signal of
    /// which path ran.
    fn how_answered(&self, query: &[f32], k: usize) -> String {
        self.explained(query, k, Some(3))
    }

    /// The same, with the rescoring pass switched off.
    fn how_answered_without_rescoring(&self, query: &[f32], k: usize) -> String {
        self.explained(query, k, None)
    }

    fn explained(&self, query: &[f32], k: usize, rescore: Option<usize>) -> String {
        let reader = self.reader();
        let ctx = QueryCtx::from_reader(&reader).with_rescore(rescore);
        let q = Query::Knn {
            field: "emb".into(),
            vector: query.to_vec(),
            k,
            num_candidates: None,
        };
        let compiled = compile(&q, &ctx).expect("compile");
        let searcher = reader.searcher();
        let top = searcher
            .search(&compiled, &TopDocs::with_limit(1).order_by_score())
            .expect("search");
        let (_, addr) = top.first().copied().expect("at least one neighbour");
        let explanation = compiled.explain(searcher, addr).expect("explain");
        serde_json::to_string(&explanation).expect("explanation json")
    }
}

// ------------------------------------------------------------------------
// The graph is on, and it agrees with the scan
// ------------------------------------------------------------------------

#[test]
fn the_graph_answers_and_agrees_with_the_exhaustive_scan() {
    let f = Fixture::with_docs(DOCS);
    assert_eq!(
        f.graph_files().len(),
        0,
        "nothing is built before it is asked for"
    );
    assert_eq!(
        f.index().build_vector_graphs(),
        1,
        "one segment, one vector field"
    );
    assert_eq!(f.graph_files().len(), 1);

    let queries = corpus(20, 0x9E37_79B9);
    for (i, q) in queries.iter().enumerate() {
        let graph = f.neighbours(q, 10, true);
        let scan = f.neighbours(q, 10, false);
        assert_eq!(graph.len(), 10);
        // Exact, not a recall threshold. At `ef=128` over 1,200 clustered
        // vectors the graph has no excuse: a threshold here would let a real
        // regression hide behind "approximate".
        assert_eq!(graph, scan, "query {i} disagreed with the scan");
    }
    assert!(
        f.how_answered(&queries[0], 10).contains("HNSW graph"),
        "the graph should be the path that answered: {}",
        f.how_answered(&queries[0], 10)
    );
}

#[test]
fn a_segment_under_the_floor_never_gets_a_graph() {
    // `MIN_NODES_FOR_GRAPH` is 1,000. Below it the scan is faster and exact,
    // so building one would be a cost with nothing on the other side.
    let f = Fixture::with_docs(200);
    assert_eq!(f.index().build_vector_graphs(), 0);
    assert_eq!(f.graph_files().len(), 0);

    let q = &corpus(1, 0x5151)[0];
    assert_eq!(f.neighbours(q, 10, true), f.neighbours(q, 10, false));
    assert!(f.how_answered(q, 10).contains("exhaustive"));
}

// ------------------------------------------------------------------------
// Every way the graph can be wrong, and the scan underneath it
// ------------------------------------------------------------------------

#[test]
fn a_corrupt_graph_answers_exactly_rather_than_failing() {
    let mut f = Fixture::with_docs(DOCS);
    f.index().build_vector_graphs();
    let q = corpus(1, 0x7777)[0].clone();
    let truth = f.neighbours(&q, 10, false);

    // The magic number survives, so this is not caught by the header: the
    // payload is simply not a graph. That is the shape a truncated write or
    // a half-restored backup takes, and it has to end in the scan rather
    // than in a 500.
    let file = f.graph_files().into_iter().next().expect("a graph file");
    let mut bytes = std::fs::read(&file).expect("read");
    for b in bytes.iter_mut().skip(12) {
        *b ^= 0xFF;
    }
    std::fs::write(&file, &bytes).expect("write");
    f.reopen();

    assert_eq!(
        f.neighbours(&q, 10, true),
        truth,
        "a corrupt graph must not change the answer"
    );
    assert!(f.how_answered(&q, 10).contains("exhaustive"));
}

#[test]
fn a_graph_from_an_unreadable_format_answers_exactly() {
    let mut f = Fixture::with_docs(DOCS);
    f.index().build_vector_graphs();
    let q = corpus(1, 0x3131)[0].clone();
    let truth = f.neighbours(&q, 10, false);

    // Bytes 8..12 are the format version. A future Wagon writing version 2
    // must not have its file decoded as though it were version 1: that is
    // the failure that arrives as a wrong answer instead of a refusal.
    let file = f.graph_files().into_iter().next().expect("a graph file");
    let mut bytes = std::fs::read(&file).expect("read");
    bytes[8..12].copy_from_slice(&99u32.to_le_bytes());
    std::fs::write(&file, &bytes).expect("write");
    f.reopen();

    assert_eq!(f.neighbours(&q, 10, true), truth);
    assert!(f.how_answered(&q, 10).contains("exhaustive"));
}

#[test]
fn a_graph_built_under_a_different_mapping_is_ignored() {
    let mut f = Fixture::with_docs(DOCS);
    f.index().build_vector_graphs();
    let q = corpus(1, 0x2468)[0].clone();
    let truth = f.neighbours(&q, 10, false);

    // A perfectly valid graph -- correct magic, correct version, correct
    // bincode -- over vectors of the wrong length. This is what an index
    // whose mapping was edited from 8 dimensions to 4 and back leaves
    // behind, and the graph would happily answer a question about a
    // different space.
    let file = f.graph_files().into_iter().next().expect("a graph file");
    let narrow: Vec<Vec<f32>> = (0..1_100).map(|i| vec![i as f32, 1.0, 0.0, 0.0]).collect();
    let points: Vec<Point<'_>> = narrow
        .iter()
        .enumerate()
        .map(|(i, v)| Point {
            doc: i as u32,
            vector: v,
        })
        .collect();
    Hnsw::build(points, 4, Similarity::Cosine)
        .save(&file)
        .expect("save");
    f.reopen();

    assert_eq!(f.neighbours(&q, 10, true), truth);
    assert!(f.how_answered(&q, 10).contains("exhaustive"));
}

#[test]
fn a_document_deleted_after_the_graph_was_built_is_never_a_neighbour() {
    let f = Fixture::with_docs(DOCS);
    f.index().build_vector_graphs();
    let q = corpus(1, 0x1357)[0].clone();
    let before = f.neighbours(&q, 10, true);
    assert_eq!(before.len(), 10);

    // The graph still holds these three. Nothing rebuilds it -- a Tantivy
    // segment's deletes do not seal a new one -- so the query path is the
    // only thing standing between a deleted document and a result list.
    for id in before.iter().take(3) {
        f.index()
            .delete_doc(&wagon_core::DocId::from(id.as_str()))
            .expect("delete");
    }
    f.index().commit().expect("commit");

    let after = f.neighbours(&q, 10, true);
    assert_eq!(after.len(), 10, "the over-fetch must still fill k");
    for id in before.iter().take(3) {
        assert!(!after.contains(id), "{id} was deleted and came back");
    }
    assert_eq!(after, f.neighbours(&q, 10, false), "still the exact answer");
}

#[test]
fn heavy_deletion_is_covered_by_the_over_fetch_rather_than_by_giving_up() {
    // Deletes are spread through the corpus, not concentrated in anyone's
    // top `k`, so asking the graph for a few more than `k` covers them. The
    // *first* version of this asked for `k + deleted`, which is also correct
    // and made a segment with 1,000 deletes run a 1,000-wide search: 279 µs
    // became 1,773 µs for a graph that had lost 5% of its documents.
    //
    // This test is what stops that fix from being quietly undone, so it
    // asserts the path as well as the answer: coming out exact by falling
    // back to the scan on every query would be correct and would have lost
    // the thing the graph is for.
    let f = Fixture::with_docs(DOCS);
    f.index().build_vector_graphs();
    for i in 0..(DOCS * 2 / 5) {
        f.index()
            .delete_doc(&wagon_core::DocId::from(format!("d{i:05}").as_str()))
            .expect("delete");
    }
    f.index().commit().expect("commit");

    for (i, q) in corpus(10, 0x8642).iter().enumerate() {
        assert_eq!(
            f.neighbours(q, 10, true),
            f.neighbours(q, 10, false),
            "query {i} disagreed with the scan at 40% deleted"
        );
        assert!(
            f.how_answered(q, 10).contains("HNSW graph"),
            "query {i} gave up on the graph at 40% deleted: {}",
            f.how_answered(q, 10)
        );
    }
}

#[test]
fn deleting_a_whole_neighbourhood_falls_back_to_the_scan() {
    // The case the over-fetch estimate does not cover, because it assumes
    // the dead are spread like any other subset: delete exactly the nearest
    // neighbours of a query and the graph's whole candidate list comes back
    // dead however wide it is. There is no estimate that survives this, only
    // the check that notices it came up short.
    let f = Fixture::with_docs(DOCS);
    f.index().build_vector_graphs();
    let q = corpus(1, 0x0BAD)[0].clone();

    for id in f.neighbours(&q, 100, false) {
        f.index()
            .delete_doc(&wagon_core::DocId::from(id.as_str()))
            .expect("delete");
    }
    f.index().commit().expect("commit");

    let got = f.neighbours(&q, 10, true);
    assert_eq!(got.len(), 10);
    assert_eq!(got, f.neighbours(&q, 10, false));
    assert!(
        f.how_answered(&q, 10).contains("exhaustive"),
        "the graph cannot answer this and must say so: {}",
        f.how_answered(&q, 10)
    );
}

#[test]
fn a_graph_whose_segment_is_gone_is_swept() {
    let mut f = Fixture::with_docs(DOCS);
    f.index().build_vector_graphs();
    let real = f.graph_files().into_iter().next().expect("a graph file");

    // A graph for a segment this index has never had. Nothing reads it --
    // graphs are keyed by segment id, so a stale one is inert rather than
    // wrong -- but left alone they accumulate one file per segment the index
    // ever merged away.
    let orphan = f
        .graph_dir()
        .join("00000000000000000000000000000000.emb.hnsw");
    std::fs::copy(&real, &orphan).expect("copy");
    let abandoned = f.graph_dir().join("whatever.emb.hnsw.building");
    std::fs::write(&abandoned, b"half a graph").expect("write");
    assert_eq!(f.graph_files().len(), 3);

    // The sweep runs at open and before every build.
    f.reopen();
    let left = f.graph_files();
    assert_eq!(
        left.len(),
        1,
        "only the live segment's graph survives: {left:?}"
    );
    assert_eq!(left[0], real);
}

// ------------------------------------------------------------------------
// The graph holds i8, and the fast field holds the truth
// ------------------------------------------------------------------------

/// A score that reaches a caller is the full-precision similarity, whatever
/// path found the document.
///
/// This is the promise quantisation could have quietly broken. The graph
/// stores `i8`, so its own notion of how near a neighbour is is off by up
/// to half a step a dimension -- and that number would otherwise flow
/// straight into `score()`, which is what a `script_score` multiplies a
/// live counter by. Bit-for-bit against the scan, not within an epsilon:
/// the rescoring pass computes the *same* expression on the *same*
/// fast-field values as the scan does, so anything less than equality means
/// it is reading something else.
#[test]
fn a_score_from_the_graph_is_the_full_precision_one() {
    let f = Fixture::with_docs(DOCS);
    f.index().build_vector_graphs();

    for q in corpus(10, 0xB0A7) {
        let graph = f.scored(&q, 10, true, Some(3));
        let scan = f.scored(&q, 10, false, None);
        assert_eq!(graph.len(), 10);
        for ((gid, gs), (sid, ss)) in graph.iter().zip(&scan) {
            assert_eq!(gid, sid, "the two paths disagreed about the documents");
            assert_eq!(
                gs.to_bits(),
                ss.to_bits(),
                "{gid}: the graph scored {gs} where the scan scored {ss}"
            );
        }
    }
    assert!(
        f.how_answered(&corpus(1, 0xB0A7)[0], 10)
            .contains("rescored"),
        "explain should say the score was rescored: {}",
        f.how_answered(&corpus(1, 0xB0A7)[0], 10)
    );
}

/// The control that stops the test above from being vacuous.
///
/// If the rescoring pass were deleted -- or never wired up -- the graph
/// would return its quantised scores and the test above would have to fail.
/// It only fails if those scores are *different*, so this asserts that they
/// are: switch rescoring off and the numbers move. A quantisation scheme
/// accurate enough to be bit-identical to full precision would be one that
/// was not quantising.
#[test]
fn without_rescoring_the_graph_returns_its_own_quantised_scores() {
    let f = Fixture::with_docs(DOCS);
    f.index().build_vector_graphs();

    let mut differed = 0usize;
    let mut compared = 0usize;
    for q in corpus(10, 0xB0A7) {
        let raw = f.scored(&q, 10, true, None);
        let exact = f.scored(&q, 10, false, None);
        for ((rid, rs), (eid, es)) in raw.iter().zip(&exact) {
            if rid != eid {
                continue;
            }
            compared += 1;
            if rs.to_bits() != es.to_bits() {
                differed += 1;
            }
            // Different, but not by much: half a quantisation step a
            // dimension is a small angle, and a scheme whose error was
            // larger than this would be losing neighbours, not just
            // decimals.
            assert!(
                (rs - es).abs() < 0.01,
                "{rid}: quantised {rs} against exact {es}, which is too far \
                 apart to be rounding"
            );
        }
    }
    assert!(compared > 50, "only {compared} scores to compare");
    assert!(
        differed * 2 > compared,
        "only {differed} of {compared} quantised scores differed from the \
         exact ones; the rescoring pass is being credited with work it is \
         not doing"
    );
    assert!(f
        .how_answered_without_rescoring(&corpus(1, 0xB0A7)[0], 10)
        .contains("quantised"));
}

/// The over-fetch multiplier earns its place, and this is the evidence.
///
/// `DEFAULT_RESCORE` is 3. On 50,000 vectors it could as well be 1 -- the
/// measurement in `docs/vector-search.md` puts the difference at 0.001
/// recall. On a graph this size, with `ef=128` reaching a tenth of it, it
/// is the difference between agreeing exactly with the exhaustive scan and
/// not: rescoring only the `k` the graph returns leaves a misranked
/// neighbour at the boundary of the top ten.
///
/// So this asserts both halves. If the first ever stops holding -- if `1x`
/// becomes exact here -- that is not a failure to paper over: it means the
/// quantiser got better and the constant should be re-derived from a fresh
/// measurement rather than left at 3 out of habit.
#[test]
fn the_over_fetch_multiplier_is_what_makes_the_graph_agree_with_the_scan() {
    let f = Fixture::with_docs(DOCS);
    f.index().build_vector_graphs();
    let queries = corpus(20, 0x243F_6A88);

    let disagreements = |multiplier: usize| {
        queries
            .iter()
            .filter(|q| {
                let graph: Vec<String> = f
                    .scored(q, 10, true, Some(multiplier))
                    .into_iter()
                    .map(|(id, _)| id)
                    .collect();
                let scan: Vec<String> = f
                    .scored(q, 10, false, None)
                    .into_iter()
                    .map(|(id, _)| id)
                    .collect();
                graph != scan
            })
            .count()
    };

    assert_eq!(
        disagreements(3),
        0,
        "the shipping multiplier must reproduce the scan exactly here"
    );
    assert!(
        disagreements(1) > 0,
        "rescoring only k is already exact on this fixture, so the over-fetch \
         is costing 3% of every query for nothing. Re-measure and lower \
         DEFAULT_RESCORE rather than deleting this test"
    );
}

/// Over-fetching for the rescoring pass must never be the reason the clause
/// gives up on the graph.
///
/// The clause abandons the graph when the fetch would walk more than half
/// of it, which is right. Deciding that on the *over-fetched* width would
/// have moved the line by the multiplier: a 1,200-node graph that served
/// `k=600` before rescoring existed would scan from `k=201` after, three
/// times sooner, for a reason nothing in the response mentions. 300 of 1,200
/// is inside the old line and three times outside it.
///
/// This is the test that would have caught that, and it is here because the
/// first version of the over-fetch did exactly it.
#[test]
fn over_fetching_to_rescore_does_not_move_the_line_where_the_graph_gives_up() {
    let f = Fixture::with_docs(DOCS);
    f.index().build_vector_graphs();
    let q = corpus(1, 0x5A5A)[0].clone();

    // k=300 of 1,200 nodes: 300 is under half, 3 x 300 is well over it.
    assert!(
        f.how_answered(&q, 300).contains("HNSW graph"),
        "rescoring turned the graph off at a k the scan-fallback allows: {}",
        f.how_answered(&q, 300)
    );
    // And at a k that is genuinely over the line, it still gives up.
    assert!(
        f.how_answered(&q, 900).contains("exhaustive"),
        "k=900 of 1,200 should be scanned: {}",
        f.how_answered(&q, 900)
    );
}

/// Deletes and the rescoring over-fetch together must still leave the
/// clause on the graph with the right answer.
///
/// **This test is weaker than it looks, and the comment it used to carry
/// claimed the strong version.** It said it covered the arithmetic that
/// sizes the fetch against the delete rate. It does not: breaking that
/// arithmetic on purpose leaves this passing, because a fetch a third of
/// the intended width still returns ten live documents and still agrees
/// with the scan. What is actually checked here is the end-to-end
/// behaviour -- deletes present, graph used, answer exact. The width itself
/// is asserted where it can be seen, in `fetch_tests` in `knn.rs`.
#[test]
fn rescoring_still_uses_the_graph_on_a_segment_with_deletes() {
    let f = Fixture::with_docs(DOCS);
    f.index().build_vector_graphs();
    for i in 0..100 {
        f.index()
            .delete_doc(&wagon_core::DocId::from(format!("d{i:05}").as_str()))
            .expect("delete");
    }
    f.index().commit().expect("commit");

    let q = corpus(1, 0x5A5A)[0].clone();
    assert_eq!(f.neighbours(&q, 10, true), f.neighbours(&q, 10, false));
    assert!(
        f.how_answered(&q, 10).contains("HNSW graph"),
        "the over-fetch should still be covered by the graph: {}",
        f.how_answered(&q, 10)
    );
}

// ------------------------------------------------------------------------
// The knob
// ------------------------------------------------------------------------

#[test]
fn num_candidates_narrows_the_search_and_a_narrow_one_loses_recall() {
    let f = Fixture::with_docs(DOCS);
    f.index().build_vector_graphs();
    let queries = corpus(40, 0xABCD);

    let recall_at = |ef: usize| {
        let reader = f.reader();
        let ctx = QueryCtx::from_reader(&reader);
        let searcher = reader.searcher();
        let mut found = 0usize;
        for q in &queries {
            let truth = f.neighbours(q, 10, false);
            let compiled = compile(
                &Query::Knn {
                    field: "emb".into(),
                    vector: q.clone(),
                    k: 10,
                    num_candidates: Some(ef),
                },
                &ctx,
            )
            .expect("compile");
            let got: Vec<String> = searcher
                .search(&compiled, &TopDocs::with_limit(10).order_by_score())
                .expect("search")
                .into_iter()
                .map(|(_, addr)| reader.document_at(addr).expect("doc").id.to_string())
                .collect();
            found += truth.iter().filter(|t| got.contains(t)).count();
        }
        found as f64 / (queries.len() * 10) as f64
    };

    let narrow = recall_at(10);
    let wide = recall_at(256);
    // The knob has to *do* something, or it is a control that lies. A
    // candidate list of 10 for 10 neighbours is the narrowest the search
    // allows, and it must cost recall that a wide one does not.
    assert!(
        wide > narrow,
        "ef=256 recalled {wide:.3}, ef=10 recalled {narrow:.3}"
    );
    assert!(
        wide > 0.99,
        "a wide search should be near-exact here, got {wide:.3}"
    );
}

#[test]
fn the_exhaustive_oracle_stays_reachable() {
    // ADR 0004 requires recall measured against brute force. A baseline you
    // can only get by deleting the graph off the disk is not a baseline, so
    // this asserts the two ways of asking for it still exist and agree.
    let f = Fixture::with_docs(DOCS);
    f.index().build_vector_graphs();
    let q = corpus(1, 0xFEED)[0].clone();

    let reader = f.reader();
    let ctx = QueryCtx::from_reader(&reader);
    let scan_ctx = ctx.clone().with_graphs(None);
    let make = |ctx: &QueryCtx| {
        compile(
            &Query::Knn {
                field: "emb".into(),
                vector: q.clone(),
                k: 10,
                num_candidates: None,
            },
            ctx,
        )
        .expect("compile")
    };
    let segment = &reader.searcher().segment_readers()[0];

    // Through the context, which is what the measurement harness uses.
    assert!(ctx.graphs.is_some());
    assert!(scan_ctx.graphs.is_none());

    // And directly on the weight, which is what a caller inside the crate
    // reaches for.
    let weight = wagon_query::knn::KnnQuery::new(
        reader.fields().clone(),
        reader.fields().fast_slot("emb").expect("slot"),
        q.clone(),
        Similarity::Cosine,
        10,
    );
    let exact: Vec<u32> = weight
        .exhaustive_hits(segment, 1.0)
        .expect("exhaustive")
        .into_iter()
        .map(|(d, _)| d)
        .collect();
    assert_eq!(exact.len(), 10);

    let through_scan_ctx = make(&scan_ctx);
    let scored = reader
        .searcher()
        .search(&through_scan_ctx, &TopDocs::with_limit(10).order_by_score())
        .expect("search");
    let mut ids: Vec<u32> = scored.into_iter().map(|(_, a)| a.doc_id).collect();
    ids.sort_unstable();
    assert_eq!(ids, exact);

    // And the graph context still answers the same question, which is what
    // makes the two comparable at all.
    let through_graph = make(&ctx);
    let mut graph_ids: Vec<u32> = reader
        .searcher()
        .search(&through_graph, &TopDocs::with_limit(10).order_by_score())
        .expect("search")
        .into_iter()
        .map(|(_, a)| a.doc_id)
        .collect();
    graph_ids.sort_unstable();
    assert_eq!(graph_ids, exact);
}

// ------------------------------------------------------------------------
// The half that is not the query path: building when a segment is sealed
// ------------------------------------------------------------------------

/// Every other test here drives the build by hand, which means every other
/// test would pass with the committer's end of this feature deleted. This is
/// the one that would not.
///
/// It polls, because a background thread has no moment a caller can wait
/// for -- that is the whole reason `build_vector_graphs` exists for the
/// others. Thirty seconds for a build that takes under two: what is being
/// asserted is that the graph arrives without anyone asking, not how fast,
/// and the bound exists only so that a broken wire fails rather than hangs.
#[test]
fn a_commit_hands_the_sealed_segment_to_the_builder() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("index");
    let index = WagonIndex::open_with(
        &path,
        schema(),
        IndexOptions {
            background_vector_graphs: true,
            ..options()
        },
    )
    .expect("open");

    for (i, v) in corpus(DOCS, 0x243F_6A88).iter().enumerate() {
        let doc = Document::new(format!("d{i:05}")).with(
            "emb",
            Value::Arr(v.iter().map(|x| Value::F64(*x as f64)).collect()),
        );
        index.index_doc(&doc).expect("index");
    }
    index.commit().expect("commit");

    let graph_dir = path.join("hnsw");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let built = std::fs::read_dir(&graph_dir)
            .map(|d| {
                d.flatten()
                    .filter(|e| e.path().extension().is_some_and(|x| x == "hnsw"))
                    .count()
            })
            .unwrap_or(0);
        if built == 1 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no graph appeared without being asked for; the commit never \
             reached the builder"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    // And the reader that comes after it routes through the graph, which is
    // the point of building it in the background rather than never.
    let q = corpus(1, 0xC0FFEE)[0].clone();
    let reader = index.reader();
    let ctx = QueryCtx::from_reader(&reader);
    let compiled = compile(
        &Query::Knn {
            field: "emb".into(),
            vector: q.clone(),
            k: 10,
            num_candidates: None,
        },
        &ctx,
    )
    .expect("compile");
    let searcher = reader.searcher();
    let (_, addr) = searcher
        .search(&compiled, &TopDocs::with_limit(1).order_by_score())
        .expect("search")[0];
    let explanation = compiled.explain(searcher, addr).expect("explain");
    let json = serde_json::to_string(&explanation).expect("json");
    assert!(json.contains("HNSW graph"), "{json}");
}
