//! Routing to a shard, against filtering one index: the honest comparison.
//!
//! `shard_fanout_cost.rs` measures a routed query at up to 11x the unsharded
//! engine, and that number flatters routing, because the two are not answering
//! the same question. A routed query searches one shard and returns what is in
//! it; the unsharded query searches everything. Of course the smaller search is
//! quicker -- it is a smaller search.
//!
//! What someone running a multi-tenant workload on the unsharded engine today
//! actually writes is a filter: `tenant = T` alongside the query, which returns
//! exactly what a shard routed on tenant would return. That is the comparison
//! that decides whether sharding is worth building, because both sides give the
//! same answer and only the mechanism differs:
//!
//!   one index, filtered   every tenant's documents in one index, narrowed by a
//!                         filter clause -- what Wagon can do right now
//!   N shards, routed      one index per tenant group, queried directly, with
//!                         no filter because the shard cannot hold anyone else
//!
//! Run: cargo test --release -p wagon-index --test routing_vs_filter -- --ignored --nocapture

use tantivy::collector::TopDocs;
use tantivy::query::{BooleanQuery, ConstScoreQuery, Occur, Query, TermQuery};
use tantivy::schema::{Field, IndexRecordOption, Value as _};
use tantivy::Term;
use wagon_core::doc::Document;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema};
use wagon_core::Value;
use wagon_index::{IndexOptions, WagonIndex};

const CORPUS: usize = 200_000;
const TOP_K: usize = 20;
const TENANTS: usize = 16;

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
        name: "routing".into(),
        id_field: "id".into(),
        fields: vec![
            keyword("id"),
            keyword("tenant"),
            text("title"),
            text("body"),
        ],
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

fn tenant_of(i: usize) -> usize {
    i % TENANTS
}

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
        .with("tenant", Value::Str(format!("t{}", tenant_of(i))))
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

/// The text part of the query, which is identical on both sides.
fn text_clauses(round: usize, body: Field, title: Field) -> Vec<(Occur, Box<dyn Query>)> {
    let a = VOCAB[round % VOCAB.len()];
    let b = VOCAB[(round * 5 + 3) % VOCAB.len()];
    vec![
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
    ]
}

/// Exactly the filter `wagon-query` compiles for a filter clause: must-match,
/// wrapped so it contributes nothing to the score (see `compile.rs`). Using a
/// bare scored `TermQuery` here would make the single index look slower than
/// Wagon actually is, and overstate routing by the difference.
fn tenant_filter(tenant: Field, t: usize) -> Box<dyn Query> {
    Box::new(ConstScoreQuery::new(
        Box::new(TermQuery::new(
            Term::from_field_text(tenant, &format!("t{t}")),
            IndexRecordOption::Basic,
        )),
        0.0,
    ))
}

/// The two sides must answer the same question, or the benchmark compares
/// nothing. Scores differ -- a shard computes IDF over its own tenant -- but
/// the set of matching documents has to be identical, and this asserts it
/// before any timing is reported.
fn assert_same_documents(
    wr: &wagon_index::IndexReader,
    shard: &wagon_index::IndexReader,
    body: Field,
    title: Field,
    tenant: Field,
    id: Field,
    t: usize,
) {
    let ids = |reader: &wagon_index::IndexReader, q: BooleanQuery| {
        let hits = reader
            .searcher()
            .search(&q, &TopDocs::with_limit(30_000).order_by_score())
            .expect("search");
        let mut out: Vec<String> = hits
            .into_iter()
            .map(|(_, addr)| {
                let d: tantivy::TantivyDocument = reader.searcher().doc(addr).expect("doc");
                d.get_first(id)
                    .and_then(|v| v.as_str().map(|s| s.to_string()))
                    .expect("id")
            })
            .collect();
        out.sort();
        out
    };

    for round in [0usize, 3, 11] {
        let mut clauses = text_clauses(round, body, title);
        clauses.push((Occur::Must, tenant_filter(tenant, t)));
        let from_filter = ids(wr, BooleanQuery::new(clauses));
        let from_shard = ids(shard, BooleanQuery::new(text_clauses(round, body, title)));
        assert_eq!(
            from_filter, from_shard,
            "round {round}: filtering one index and routing to a shard \
             returned different documents, so the timings below compare \
             two different questions"
        );
        assert!(
            !from_filter.is_empty(),
            "round {round} matched nothing, so the check proves nothing"
        );
    }
}

#[test]
#[ignore = "a measurement, not a guard; run with --ignored --nocapture"]
fn routing_against_filtering() {
    let clients = std::thread::available_parallelism().map_or(8, |n| n.get());
    let secs = 4.0;
    println!(
        "\n{CORPUS} documents over {TENANTS} tenants, \
         {clients} concurrent clients, {secs}s each\n"
    );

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

    // One index holding every tenant, narrowed by a filter. What Wagon does today.
    let (_wd, whole) = build(0..CORPUS);
    let wr = whole.reader();
    let body = whole.fields().field("body").expect("body");
    let title = whole.fields().field("title").expect("title");
    let tenant = whole.fields().field("tenant").expect("tenant");

    let filtered = run(&|r| {
        let mut clauses = text_clauses(r, body, title);
        clauses.push((Occur::Must, tenant_filter(tenant, r % TENANTS)));
        let hits = wr
            .searcher()
            .search(
                &BooleanQuery::new(clauses),
                &TopDocs::with_limit(TOP_K).order_by_score(),
            )
            .expect("search");
        std::hint::black_box(hits);
    });
    println!("  one index, tenant filter   {filtered:9.0} queries/s");

    // One index per tenant, queried directly. No filter: the shard cannot hold
    // another tenant's documents, so there is nothing to exclude.
    let shards: Vec<_> = (0..TENANTS)
        .map(|t| build((0..CORPUS).filter(move |i| tenant_of(*i) == t)))
        .collect();
    let readers: Vec<_> = shards.iter().map(|(_, ix)| ix.reader()).collect();

    // Same question on both sides, checked before anything is timed.
    let id = whole.fields().field("id").expect("id");
    assert_same_documents(&wr, &readers[3], body, title, tenant, id, 3);
    println!("  (both sides return the same documents)");

    let routed = run(&|r| {
        let hits = readers[r % TENANTS]
            .searcher()
            .search(
                &BooleanQuery::new(text_clauses(r, body, title)),
                &TopDocs::with_limit(TOP_K).order_by_score(),
            )
            .expect("search");
        std::hint::black_box(hits);
    });
    println!(
        "  {TENANTS} shards, routed        {routed:9.0} queries/s   \
         x{:.2} the filtered single index",
        routed / filtered
    );
    println!();
}
