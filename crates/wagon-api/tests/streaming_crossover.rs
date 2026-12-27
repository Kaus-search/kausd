//! Where streaming stops being the cheaper answer.
//!
//! The issue that asked for streaming mode said the measurement was part of
//! the feature: "needs a measured answer to 'how many documents per key
//! before this is worse', published rather than hand-waved". This is that
//! measurement. Run it with
//!
//! ```text
//! cargo test -p wagon-api --release --test streaming_crossover -- --ignored --nocapture
//! ```
//!
//! and it prints the table in `docs/streaming.md`.

use std::collections::BTreeMap;
use std::time::Instant;
use wagon_api::engine::Engine;
use wagon_api::{EngineOptions, TantivyEngine};
use wagon_core::doc::Document;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema};
use wagon_core::{DocId, Query, SearchRequest, Value, WriteOp};

fn field(name: &str, ftype: FieldType, indexed: bool, fast: bool) -> FieldDef {
    FieldDef {
        name: name.into(),
        ftype,
        stored: true,
        indexed,
        fast,
        multi: false,
    }
}

fn build(dir: &std::path::Path, streaming: bool) -> TantivyEngine {
    let engine = TantivyEngine::open(EngineOptions {
        data_dir: dir.to_path_buf(),
        snapshot_interval: None,
        ..Default::default()
    })
    .expect("open engine");
    engine
        .create_index(IndexSchema {
            name: "mail".into(),
            id_field: "id".into(),
            fields: vec![
                field("id", FieldType::Keyword { lowercase: false }, true, true),
                field("owner", FieldType::Keyword { lowercase: false }, true, true),
                field(
                    "body",
                    FieldType::Text {
                        analyzer: "standard".into(),
                        search_as_you_type: false,
                        positions: true,
                    },
                    true,
                    false,
                ),
            ],
            counters: Vec::new(),
            analyzers: Vec::new(),
            streaming: streaming.then(|| "owner".to_string()),
            commit_interval_ms: 100,
            shards: 1,
            routing_field: None,
            shard_nodes: None,
            placement_version: 0,
        })
        .expect("create index");
    engine
}

/// `owners` mailboxes of `per_owner` messages each, with bodies of about two
/// hundred words.
///
/// The length matters more than anything else here. An earlier version of
/// this used a three-word subject and found indexed search ahead at every
/// size -- which was true of that corpus and said nothing about the
/// question, because the saving streaming mode offers *is* the cost of
/// inverting the text, and there was hardly any text to invert.
fn fill(engine: &TantivyEngine, owners: usize, per_owner: usize) -> f64 {
    let words = [
        "invoice", "lunch", "holiday", "server", "report", "meeting", "photos", "contract",
        "renewal", "ticket",
    ];
    let start = Instant::now();
    let mut n = 0u64;
    for owner in 0..owners {
        for i in 0..per_owner {
            let mut body = String::with_capacity(1_400);
            for w in 0..200usize {
                body.push_str(words[(i + w * 7) % words.len()]);
                body.push(' ');
            }
            let mut fields = BTreeMap::new();
            fields.insert("id".into(), Value::Str(format!("{owner}-{i}")));
            fields.insert("owner".into(), Value::Str(format!("u{owner}")));
            fields.insert("body".into(), Value::Str(body));
            engine
                .apply(
                    "mail",
                    WriteOp::Index {
                        doc: Document {
                            id: DocId::from(format!("{owner}-{i}")),
                            fields,
                        },
                        if_version: None,
                    },
                )
                .expect("write");
            n += 1;
        }
    }
    engine.refresh("mail").expect("refresh");
    let secs = start.elapsed().as_secs_f64();
    n as f64 / secs
}

fn query_one_slice(engine: &TantivyEngine, owner: &str, rounds: usize) -> f64 {
    let req = SearchRequest {
        index: "mail".into(),
        query: Query::Bool {
            must: vec![Query::Match {
                field: "body".into(),
                text: "invoice".into(),
                operator: None,
                fuzziness: None,
                boost: None,
                minimum_should_match: None,
                options: Default::default(),
            }],
            filter: vec![Query::Term {
                field: "owner".into(),
                value: Value::Str(owner.into()),
                case_insensitive: false,
            }],
            should: Vec::new(),
            must_not: Vec::new(),
            minimum_should_match: None,
        },
        from: 0,
        size: 10,
        sort: Vec::new(),
        collapse: None,
        aggs: Default::default(),
        source: Vec::new(),
        source_exclude: Vec::new(),
        params: Default::default(),
        rerank: None,
        timeout_ms: None,
        track_total_hits: false,
        routing: None,
        cursor: None,
        highlight: None,
        search_after: Vec::new(),
        post_filter: None,
    };
    // Warm, then measure.
    engine.search(&req, None).expect("search");
    let start = Instant::now();
    for _ in 0..rounds {
        engine.search(&req, None).expect("search");
    }
    start.elapsed().as_secs_f64() * 1e3 / rounds as f64
}

#[test]
#[ignore = "a measurement; run with --ignored --nocapture"]
fn where_streaming_stops_paying() {
    println!();
    println!("  docs/slice   mode        write docs/s    query ms   verdict");
    println!("  ---------------------------------------------------------------");

    for &per_owner in &[100usize, 1_000, 10_000, 50_000] {
        // One slice's size is what matters, so hold the corpus at a few
        // slices and grow each one.
        let owners = 4;
        let mut line = Vec::new();
        for streaming in [false, true] {
            let dir = tempfile::tempdir().expect("tempdir");
            let engine = build(dir.path(), streaming);
            let write = fill(&engine, owners, per_owner);
            let rounds = if per_owner > 10_000 { 5 } else { 50 };
            let query = query_one_slice(&engine, "u0", rounds);
            line.push((write, query));
        }
        let (iw, iq) = line[0];
        let (sw, sq) = line[1];
        // Streaming is worth it only if what it saves on write outweighs
        // what it costs on read. Both as ratios, so the comparison does not
        // depend on the units.
        let write_gain = sw / iw.max(1e-9);
        let query_cost = sq / iq.max(1e-9);
        let verdict = if write_gain >= query_cost {
            "streaming wins"
        } else {
            "indexed wins"
        };
        println!("  {per_owner:>10}   indexed     {iw:>10.0}    {iq:>8.2}");
        println!("  {per_owner:>10}   streaming   {sw:>10.0}    {sq:>8.2}   {verdict}");
    }
    println!();
}
