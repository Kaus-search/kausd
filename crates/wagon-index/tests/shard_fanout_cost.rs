//! What does fanning a query out across shards cost, before any network?
//!
//! Sharding a search means asking every shard and merging what comes back, so
//! a query's latency stops being one index's latency and becomes the slowest
//! of N, plus the merge. That cost exists even with every shard in the same
//! process on the same machine: it is the floor that a distributed version
//! then adds network round trips to, so measuring it here bounds the best a
//! multi-machine version could possibly do.
//!
//! Three things are measured over the same corpus and the same queries:
//!
//!   one index        the unsharded engine as it is today
//!   N shards, local  fanned out and merged, each shard scoring on its own
//!                    statistics -- what OpenSearch does by default
//!   N shards, global each shard scored against the summed statistics of all
//!                    of them, which is what keeps scores identical to the
//!                    unsharded engine (see tests/global_idf.rs)
//!
//! The difference between the last two is the price of keeping Wagon's scoring
//! guarantee when sharded. In a distributed engine that difference is a whole
//! extra round trip before scoring can start -- it is what OpenSearch calls
//! `dfs_query_then_fetch`, and why its default is the cheaper, less accurate
//! one.
//!
//! Run: cargo test --release -p wagon-index --test shard_fanout_cost -- --ignored --nocapture

use tantivy::collector::TopDocs;
use tantivy::query::{Bm25StatisticsProvider, BooleanQuery, Occur, Query, TermQuery};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{Searcher, Term};
use wagon_core::doc::Document;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema};
use wagon_core::Value;
use wagon_index::{IndexOptions, WagonIndex};

const CORPUS: usize = 200_000;
const TOP_K: usize = 20;
const ROUNDS: usize = 300;

fn keyword(name: &str) -> FieldDef {
    FieldDef {
        name: name.into(),
        ftype: FieldType::Keyword { lowercase: false },
        stored: true,
        indexed: true,
        fast: true,
        multi: false,
    }
}

fn text(name: &str) -> FieldDef {
    FieldDef {
        name: name.into(),
        ftype: FieldType::Text {
            analyzer: "standard".into(),
            search_as_you_type: false,
            positions: true,
        },
        stored: true,
        indexed: true,
        fast: false,
        multi: false,
    }
}

fn schema() -> IndexSchema {
    IndexSchema {
        streaming: None,
        analyzers: Vec::new(),
        name: "fanout".into(),
        id_field: "id".into(),
        fields: vec![keyword("id"), text("title"), text("body")],
        counters: Vec::new(),
        commit_interval_ms: 1_000,
        shards: 1,
        routing_field: None,
        shard_nodes: None,
        placement_version: 0,
    }
}

const VOCAB: &[&str] = &[
    "alpha", "beta", "gamma", "delta", "signal", "vector", "matrix", "kernel", "buffer", "stream",
    "index", "query", "engine", "record", "column", "segment", "cluster", "region", "author",
    "title", "common", "frequent", "ordinary", "unusual", "scarce",
];

fn doc(i: usize) -> Document {
    let title: String = (0..6)
        .map(|k| VOCAB[(i * 3 + k) % VOCAB.len()])
        .collect::<Vec<_>>()
        .join(" ");
    let body: String = (0..60)
        .map(|k| VOCAB[(i * 7 + k * 13) % VOCAB.len()])
        .collect::<Vec<_>>()
        .join(" ");
    Document::new(format!("d{i}"))
        .with("id", Value::Str(format!("d{i}")))
        .with("title", Value::Str(title))
        .with("body", Value::Str(body))
}

fn build(docs: impl Iterator<Item = usize>) -> (tempfile::TempDir, WagonIndex) {
    let dir = tempfile::tempdir().expect("tempdir");
    let index = WagonIndex::open_with(
        dir.path(),
        schema(),
        IndexOptions {
            writer_threads: 2,
            background_commit: false,
            ..IndexOptions::default()
        },
    )
    .expect("open");
    for i in docs {
        index.index_doc(&doc(i)).expect("index_doc");
    }
    index.commit().expect("commit");
    (dir, index)
}

struct GlobalStats {
    searchers: Vec<Searcher>,
}

impl Bm25StatisticsProvider for GlobalStats {
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        self.searchers
            .iter()
            .try_fold(0u64, |acc, s| s.total_num_tokens(field).map(|n| acc + n))
    }
    fn total_num_docs(&self) -> tantivy::Result<u64> {
        self.searchers
            .iter()
            .try_fold(0u64, |acc, s| s.total_num_docs().map(|n| acc + n))
    }
    fn doc_freq(&self, term: &Term) -> tantivy::Result<u64> {
        self.searchers
            .iter()
            .try_fold(0u64, |acc, s| s.doc_freq(term).map(|n| acc + n))
    }
}

fn query_for(round: usize, body: Field, title: Field) -> BooleanQuery {
    let a = VOCAB[round % VOCAB.len()];
    let b = VOCAB[(round * 5 + 3) % VOCAB.len()];
    let clauses: Vec<(Occur, Box<dyn Query>)> = vec![
        (
            Occur::Should,
            Box::new(TermQuery::new(
                Term::from_field_text(body, a),
                IndexRecordOption::WithFreqs,
            )) as Box<dyn Query>,
        ),
        (
            Occur::Should,
            Box::new(TermQuery::new(
                Term::from_field_text(body, b),
                IndexRecordOption::WithFreqs,
            )),
        ),
        (
            Occur::Should,
            Box::new(TermQuery::new(
                Term::from_field_text(title, a),
                IndexRecordOption::WithFreqs,
            )),
        ),
    ];
    BooleanQuery::new(clauses)
}

fn pct(mut v: Vec<f64>, p: f64) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).expect("no NaN"));
    let idx = ((v.len() as f64 - 1.0) * p).round() as usize;
    v[idx]
}

#[test]
#[ignore = "a measurement, not a guard; run with --ignored --nocapture"]
fn what_fanning_out_costs() {
    println!("\ncorpus {CORPUS} documents, top {TOP_K}, {ROUNDS} queries each\n");

    let (_wd, whole) = build(0..CORPUS);
    let wr = whole.reader();
    let body = whole.fields().field("body").expect("body");
    let title = whole.fields().field("title").expect("title");

    // Baseline: the engine as it ships.
    let mut single = Vec::with_capacity(ROUNDS);
    for r in 0..ROUNDS {
        let q = query_for(r, body, title);
        let t = std::time::Instant::now();
        let hits = wr
            .searcher()
            .search(&q, &TopDocs::with_limit(TOP_K).order_by_score())
            .expect("search");
        single.push(t.elapsed().as_secs_f64() * 1000.0);
        std::hint::black_box(hits);
    }
    println!(
        "  one index          p50 {:6.2} ms   p95 {:6.2} ms",
        pct(single.clone(), 0.50),
        pct(single.clone(), 0.95)
    );

    for shards in [4usize, 8, 16] {
        let built: Vec<_> = (0..shards)
            .map(|s| build((0..CORPUS).filter(move |i| i % shards == s)))
            .collect();
        let readers: Vec<_> = built.iter().map(|(_, ix)| ix.reader()).collect();
        let stats = GlobalStats {
            searchers: readers.iter().map(|r| r.searcher().clone()).collect(),
        };

        for (label, global) in [("local  ", false), ("global ", true)] {
            let mut lat = Vec::with_capacity(ROUNDS);
            for r in 0..ROUNDS {
                let q = query_for(r, body, title);
                let t = std::time::Instant::now();
                // Every shard searched at once, as a distributed engine would.
                let mut merged: Vec<(f32, usize)> = std::thread::scope(|sc| {
                    let handles: Vec<_> = readers
                        .iter()
                        .enumerate()
                        .map(|(si, reader)| {
                            let q = &q;
                            let stats = &stats;
                            sc.spawn(move || {
                                let coll = TopDocs::with_limit(TOP_K).order_by_score();
                                let hits = if global {
                                    reader
                                        .searcher()
                                        .search_with_statistics_provider(q, &coll, stats)
                                        .expect("search")
                                } else {
                                    reader.searcher().search(q, &coll).expect("search")
                                };
                                hits.into_iter().map(|(s, _)| (s, si)).collect::<Vec<_>>()
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .flat_map(|h| h.join().expect("shard thread"))
                        .collect()
                });
                // The coordinator's merge: order the union, keep the top K.
                merged.sort_by(|a, b| b.0.partial_cmp(&a.0).expect("no NaN"));
                merged.truncate(TOP_K);
                lat.push(t.elapsed().as_secs_f64() * 1000.0);
                std::hint::black_box(merged);
            }
            let p50 = pct(lat.clone(), 0.50);
            let p95 = pct(lat.clone(), 0.95);
            println!(
                "  {shards:>2} shards, {label}  p50 {p50:6.2} ms   p95 {p95:6.2} ms   \
                 p50 x{:.2}  p95 x{:.2}",
                p50 / pct(single.clone(), 0.50),
                p95 / pct(single.clone(), 0.95),
            );
        }
    }
    println!();
}

/// The same question under load, which is the one that decides hardware.
///
/// The measurement above gives a query the whole machine: each shard searches
/// its slice on its own thread, so sharding looks like a speed-up. A server
/// does not work that way. With every core already busy serving other queries,
/// splitting one query across threads wins nothing -- there is no idle core to
/// win with -- and all that is left of sharding is its cost: N posting-list
/// setups instead of one, N collectors, N result sets to merge.
///
/// So this saturates the machine with concurrent clients and counts completed
/// queries. Throughput here is what decides how many machines a given query
/// load needs, which is the whole claim sharding has to survive: better
/// performance on fewer resources.
#[test]
#[ignore = "a measurement, not a guard; run with --ignored --nocapture"]
fn what_fanning_out_costs_under_load() {
    let clients = std::thread::available_parallelism().map_or(8, |n| n.get());
    let secs = 4.0;
    println!("\nsaturated: {clients} concurrent clients, {secs}s each, corpus {CORPUS}\n");

    let (_wd, whole) = build(0..CORPUS);
    let wr = whole.reader();
    let body = whole.fields().field("body").expect("body");
    let title = whole.fields().field("title").expect("title");

    let run = |search: &(dyn Fn(usize) + Sync)| -> f64 {
        let done = std::sync::atomic::AtomicUsize::new(0);
        let start = std::time::Instant::now();
        std::thread::scope(|sc| {
            for c in 0..clients {
                let done = &done;
                sc.spawn(move || {
                    let mut r = c * 7919;
                    while start.elapsed().as_secs_f64() < secs {
                        search(r);
                        r = r.wrapping_add(1);
                        done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                });
            }
        });
        done.load(std::sync::atomic::Ordering::Relaxed) as f64 / start.elapsed().as_secs_f64()
    };

    let base = run(&|r| {
        let q = query_for(r, body, title);
        let hits = wr
            .searcher()
            .search(&q, &TopDocs::with_limit(TOP_K).order_by_score())
            .expect("search");
        std::hint::black_box(hits);
    });
    println!("  one index          {base:9.0} queries/s");

    for shards in [4usize, 8, 16] {
        let built: Vec<_> = (0..shards)
            .map(|s| build((0..CORPUS).filter(move |i| i % shards == s)))
            .collect();
        let readers: Vec<_> = built.iter().map(|(_, ix)| ix.reader()).collect();
        let stats = GlobalStats {
            searchers: readers.iter().map(|r| r.searcher().clone()).collect(),
        };

        for (label, global) in [("local  ", false), ("global ", true)] {
            let qps = run(&|r| {
                let q = query_for(r, body, title);
                // Under saturation a client gathers its shards itself: there is
                // no spare core to fan out onto. Across machines the shards run
                // in parallel instead, but the CPU each one burns is the same,
                // and that total is what this counts.
                let mut merged: Vec<(f32, usize)> = Vec::with_capacity(shards * TOP_K);
                for (si, reader) in readers.iter().enumerate() {
                    let coll = TopDocs::with_limit(TOP_K).order_by_score();
                    let hits = if global {
                        reader
                            .searcher()
                            .search_with_statistics_provider(&q, &coll, &stats)
                            .expect("search")
                    } else {
                        reader.searcher().search(&q, &coll).expect("search")
                    };
                    merged.extend(hits.into_iter().map(|(s, _)| (s, si)));
                }
                merged.sort_by(|a, b| b.0.partial_cmp(&a.0).expect("no NaN"));
                merged.truncate(TOP_K);
                std::hint::black_box(merged);
            });
            println!(
                "  {shards:>2} shards, {label}  {qps:9.0} queries/s   x{:.2} the unsharded engine",
                qps / base
            );
        }

        // Routed: the query carries a key, so it goes to exactly one shard and
        // the other N-1 never hear about it. There is no fan-out to pay for and
        // no merge, and the one shard searched holds 1/N of the documents. This
        // is the case `_routing` exists for, and the only sharding that makes a
        // query cheaper rather than merely spreading it.
        let qps = run(&|r| {
            let q = query_for(r, body, title);
            let shard = r % shards; // the routing key's hash, in effect
            let hits = readers[shard]
                .searcher()
                .search(&q, &TopDocs::with_limit(TOP_K).order_by_score())
                .expect("search");
            std::hint::black_box(hits);
        });
        println!(
            "  {shards:>2} shards, routed   {qps:9.0} queries/s   x{:.2} the unsharded engine",
            qps / base
        );
    }
    println!();
}
