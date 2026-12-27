//! How fast can one index absorb writes from several threads at once?
//!
//! This decides a design question rather than guarding behaviour, so it is
//! `#[ignore]`d: run it by hand with `--ignored --nocapture`. Tantivy's
//! `add_document` takes `&self` and hands work to the writer's own threads, so
//! in principle many callers can feed one index. If that holds, Wagon can get
//! parallel writes by giving an index several write streams while keeping a
//! single Tantivy index underneath -- which leaves searching, scoring and
//! aggregation exactly as they are. If it does not hold, the shards have to be
//! separate indices and the whole read path has to learn to merge across them.

use std::sync::Arc;
use std::time::Instant;
use wagon_core::doc::Document;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema};
use wagon_core::Value;
use wagon_index::{IndexOptions, WagonIndex};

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
        name: "bench".into(),
        id_field: "id".into(),
        fields: vec![keyword("id"), keyword("grp"), text("title"), text("body")],
        counters: Vec::new(),
        commit_interval_ms: 1_000,
        shards: 1,
        routing_field: None,
        shard_nodes: None,
        placement_version: 0,
    }
}

const WORDS: &[&str] = &[
    "alpha", "beta", "gamma", "delta", "signal", "vector", "matrix", "kernel", "buffer", "stream",
    "index", "query", "engine", "record", "column", "segment", "cluster", "region", "author",
    "title",
];

fn doc(i: usize) -> Document {
    let title: String = (0..5)
        .map(|k| WORDS[(i + k) % WORDS.len()])
        .collect::<Vec<_>>()
        .join(" ");
    let body: String = (0..40)
        .map(|k| WORDS[(i * 7 + k) % WORDS.len()])
        .collect::<Vec<_>>()
        .join(" ");
    Document::new(format!("d{i}"))
        .with("id", Value::Str(format!("d{i}")))
        .with("grp", Value::Str("all".into()))
        .with("title", Value::Str(title))
        .with("body", Value::Str(body))
}

fn run(threads_feeding: usize, writer_threads: usize, per_thread: usize) {
    let dir = tempfile::tempdir().expect("tempdir");
    let index = Arc::new(
        WagonIndex::open_with(
            dir.path(),
            schema(),
            IndexOptions {
                writer_threads,
                background_commit: false,
                ..IndexOptions::default()
            },
        )
        .expect("open"),
    );

    let started = Instant::now();
    std::thread::scope(|s| {
        for t in 0..threads_feeding {
            let index = Arc::clone(&index);
            s.spawn(move || {
                let base = t * per_thread;
                for i in 0..per_thread {
                    index.index_doc(&doc(base + i)).expect("index_doc");
                }
            });
        }
    });
    index.commit().expect("commit");
    let elapsed = started.elapsed();

    let total = threads_feeding * per_thread;
    // A run that indexed the wrong number of documents is not a measurement.
    let counted = index.reader().searcher().num_docs() as usize;
    assert_eq!(counted, total, "indexed {counted} of {total} documents");

    println!(
        "  feeders={threads_feeding:>3}  writer_threads={writer_threads:>2}  \
         {:>9} docs/s  ({:.2}s)",
        format_thousands((total as f64 / elapsed.as_secs_f64()) as u64),
        elapsed.as_secs_f64(),
    );
}

fn format_thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[test]
#[ignore = "a measurement, not a guard: cargo test -p wagon-index --test write_concurrency -- --ignored --nocapture"]
fn one_index_under_many_writers() {
    println!("\nOne Tantivy index, fed by several threads at once:");
    for feeders in [1usize, 2, 4, 8, 16, 32] {
        run(feeders, 8, 20_000);
    }
    println!("\nThe same, with more of Tantivy's own indexing threads:");
    for writer_threads in [2usize, 8, 16, 32] {
        run(16, writer_threads, 20_000);
    }
}
