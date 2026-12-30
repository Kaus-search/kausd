//! What a node was told, it still knows: after a crash, a power cut, a change
//! of mapping, a restored backup or a delete that did not finish.
//!
//! A crash is a copy of the data directory taken while the engine is running,
//! opened as a second engine. Nothing is flushed for the copy's sake, so it is
//! what a killed process leaves. `scripts/power-cut` does the same to the
//! whole server, with everything that was never synced missing.

mod common;

use common::crash;
use serde_json::json;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use wagon_api::engine::{Engine, WriteAck};
use wagon_api::{EngineOptions, TantivyEngine};
use wagon_core::schema::{FieldDef, IndexSchema};
use wagon_core::{Query, Result, SearchRequest, WagonError, WriteOp};
use wagon_snapshot::repository::Repository;

fn options(dir: &Path) -> EngineOptions {
    EngineOptions {
        data_dir: dir.to_path_buf(),
        snapshot_interval: None,
        wal_segment_bytes: 500,
        ..Default::default()
    }
}

fn open(dir: &Path) -> TantivyEngine {
    TantivyEngine::open(options(dir)).expect("open")
}

fn field(name: &str, ftype: &str) -> FieldDef {
    serde_json::from_value(json!({
        "name": name, "type": ftype, "stored": true, "indexed": true, "fast": true
    }))
    .expect("field")
}

fn schema(shards: usize) -> IndexSchema {
    serde_json::from_value(json!({
        "name": "t", "id_field": "id", "commit_interval_ms": 10, "shards": shards,
        "fields": [field("id", "keyword"), field("tag", "keyword"), field("n", "i64")],
        "counters": [{"name": "likes", "type": "i64", "default": 0}],
    }))
    .expect("schema")
}

fn write(engine: &TantivyEngine, op: serde_json::Value) -> Result<WriteAck> {
    engine.apply("t", serde_json::from_value::<WriteOp>(op).expect("op"))
}

fn put(engine: &TantivyEngine, id: &str, tag: &str) {
    write(
        engine,
        json!({"op": "index", "doc": {"id": id, "tag": tag}}),
    )
    .expect("put");
}

fn like(engine: &TantivyEngine, id: &str, by: i64) {
    let ops = json!([{"kind": "incr", "name": "likes", "by": by}]);
    write(engine, json!({"op": "counters", "id": id, "ops": ops})).expect("like");
}

fn likes(engine: &TantivyEngine, id: &str) -> serde_json::Value {
    let counters = engine.counters_get("t", &id.to_string()).expect("counters");
    serde_json::to_value(counters).unwrap()["counters"]["likes"].clone()
}

fn found(engine: &TantivyEngine, query: serde_json::Value) -> Vec<String> {
    engine.refresh("t").expect("refresh");
    let request: SearchRequest =
        serde_json::from_value(json!({"index": "t", "size": 1000, "query": query})).unwrap();
    let hits = engine.search(&request, None).expect("search").hits;
    let mut ids: Vec<String> = hits.into_iter().map(|h| h.id).collect();
    ids.sort();
    ids
}

fn everything() -> serde_json::Value {
    json!({"type": "match_all"})
}

fn copy(from: &Path, to: &Path) {
    wagon_ingest::fsutil::copy_dir_all(from, to).expect("copy");
}

fn version(engine: &TantivyEngine, id: &str) -> u64 {
    let doc = engine.doc_get("t", &id.to_string()).expect("get");
    doc.expect("the document is there").version
}

#[test]
fn adding_a_field_keeps_counters_and_versions() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    engine.create_index(schema(1)).unwrap();
    put(&engine, "a", "one");
    put(&engine, "a", "two");
    like(&engine, "a", 7);
    // Counted and never written: a counter needs no document.
    like(&engine, "elsewhere", 3);

    engine
        .add_fields("t", vec![field("extra", "keyword")])
        .unwrap();
    let check = |engine: &TantivyEngine| {
        assert_eq!(likes(engine, "a"), json!(7));
        assert_eq!(likes(engine, "elsewhere"), json!(3));
        assert_eq!(version(engine, "a"), 2);
        assert_eq!(found(engine, everything()), ["a"]);
    };
    check(&engine);
    write(
        &engine,
        json!({"op": "index", "doc": {"id": "b", "extra": "x"}}),
    )
    .unwrap();
    let left = crash(dir.path());
    let engine = open(left.path());
    let extra = json!({"type": "term", "field": "extra", "value": "x"});
    assert_eq!(found(&engine, extra), ["b"]);
    write(&engine, json!({"op": "delete", "id": "b"})).unwrap();
    check(&engine);
}

#[test]
fn a_crash_while_adding_a_field_leaves_the_index_before_or_after() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    engine.create_index(schema(1)).unwrap();
    put(&engine, "a", "one");
    like(&engine, "a", 7);
    let schemas = tempfile::tempdir().unwrap();
    copy(&dir.path().join("schemas"), schemas.path());
    engine
        .add_fields("t", vec![field("extra", "keyword")])
        .unwrap();

    // The rebuilt index is published and the schema is not written yet.
    let left = crash(dir.path());
    copy(schemas.path(), &left.path().join("schemas"));
    let engine = open(left.path());
    write(
        &engine,
        json!({"op": "index", "doc": {"id": "b", "extra": "x"}}),
    )
    .unwrap();
    let extra = json!({"type": "term", "field": "extra", "value": "x"});
    assert_eq!(found(&engine, extra), ["b"]);
    assert_eq!(found(&engine, everything()), ["a", "b"]);
    assert_eq!(likes(&engine, "a"), json!(7));
}

#[test]
fn nothing_written_while_fields_are_added_is_lost() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    engine.create_index(schema(1)).unwrap();
    put(&engine, "seed", "s");
    let done = AtomicBool::new(false);
    let written: Vec<String> = std::thread::scope(|scope| {
        let writers: Vec<_> = (0..4)
            .map(|w| {
                let (engine, done) = (&engine, &done);
                scope.spawn(move || {
                    let mut ids = Vec::new();
                    while !done.load(Ordering::Relaxed) {
                        let id = format!("{w}-{}", ids.len());
                        put(engine, &id, "x");
                        like(engine, &id, 1);
                        // A reader must never be told the index is not there.
                        engine.count("t", &Query::MatchAll).expect("count");
                        ids.push(id);
                    }
                    ids
                })
            })
            .collect();
        // Two at a time, some of them the same field.
        std::thread::scope(|adding| {
            for a in 0..2 {
                let engine = &engine;
                adding.spawn(move || {
                    for i in 0..6 {
                        let name = format!("f{}", i + a);
                        let added = engine.add_fields("t", vec![field(&name, "keyword")]);
                        added.expect("add");
                        std::thread::sleep(Duration::from_millis(5));
                    }
                });
            }
        });
        done.store(true, Ordering::Relaxed);
        writers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect()
    });
    let left = crash(dir.path());
    for engine in [&engine, &open(left.path())] {
        assert_eq!(found(engine, everything()).len(), written.len() + 1);
        for id in &written {
            assert_eq!(likes(engine, id), json!(1), "{id}");
        }
        assert_eq!(engine.index_info("t").unwrap().schema.fields.len(), 3 + 7);
    }
}

#[test]
fn a_field_can_be_added_while_a_scroll_is_open() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    engine.create_index(schema(1)).unwrap();
    for i in 0..5 {
        put(&engine, &format!("{i}"), "x");
    }
    engine.refresh("t").unwrap();
    let request: SearchRequest = serde_json::from_value(json!({
        "index": "t", "size": 2, "query": everything(),
        "sort": [{"field": "id", "desc": false}],
    }))
    .unwrap();
    let minute = 60_000;
    let (first, id) = engine.scroll_start(&request, minute, None).unwrap();
    assert_eq!(first.hits.len(), 2);
    engine
        .add_fields("t", vec![field("extra", "keyword")])
        .unwrap();
    put(&engine, "00", "later");
    engine.refresh("t").unwrap();
    // It goes on as it began, bodies included.
    let mut seen = Vec::new();
    loop {
        let (page, _) = engine.scroll_next(&id, minute, None).unwrap();
        if page.hits.is_empty() {
            break;
        }
        for hit in page.hits {
            assert_eq!(hit.source.expect("source")["tag"], json!("x").into());
            seen.push(hit.id);
        }
    }
    assert_eq!(seen, ["2", "3", "4"]);
}

#[test]
fn adding_a_field_keeps_documents_the_store_has_evicted() {
    let dir = tempfile::tempdir().unwrap();
    let engine = TantivyEngine::open(EngineOptions {
        doc_cache_entries: Some(4),
        ..options(dir.path())
    })
    .unwrap();
    engine.create_index(schema(1)).unwrap();
    for i in 0..200 {
        put(&engine, &format!("{i:03}"), "x");
    }
    put(&engine, "000", "again");
    engine.refresh("t").unwrap();
    engine
        .add_fields("t", vec![field("extra", "keyword")])
        .unwrap();
    assert_eq!(found(&engine, everything()).len(), 200);
    assert_eq!(version(&engine, "000"), 2);
    assert_eq!(version(&engine, "150"), 1);
}

/// Snapshots are synced as they are taken and the log every 200 ms, so a power
/// cut can leave a snapshot of writes the log no longer has.
#[test]
fn writes_after_a_power_cut_that_shortened_the_log_are_kept() {
    for shards in [1, 3] {
        let dir = tempfile::tempdir().unwrap();
        let engine = open(dir.path());
        engine.create_index(schema(shards)).unwrap();
        for i in 0..10 {
            put(&engine, &format!("early{i}"), "x");
        }
        let log = tempfile::tempdir().unwrap();
        copy(&dir.path().join("indices/t/wal"), log.path());
        for i in 0..10 {
            put(&engine, &format!("late{i}"), "x");
        }
        engine.snapshot().unwrap();
        let left = crash(dir.path());
        let wal = left.path().join("indices/t/wal");
        std::fs::remove_dir_all(&wal).unwrap();
        copy(log.path(), &wal);

        let engine = open(left.path());
        assert_eq!(found(&engine, everything()).len(), 20);
        for i in 0..5 {
            put(&engine, &format!("new{i}"), "x");
        }
        like(&engine, "new0", 1);
        assert_eq!(found(&engine, everything()).len(), 25, "{shards} shards");
        let engine = open(crash(left.path()).path());
        assert_eq!(found(&engine, everything()).len(), 25, "{shards} shards");
        assert_eq!(likes(&engine, "new0"), json!(1));
    }
}

#[test]
fn a_restart_does_not_repeat_an_update_that_created_its_document() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    engine.create_index(schema(1)).unwrap();
    for _ in 0..3 {
        let ops = json!([{"kind": "incr", "field": "n", "by": 1}]);
        let upsert = json!({"id": "a", "n": 0});
        write(
            &engine,
            json!({"op": "update", "id": "a", "ops": ops, "upsert": upsert}),
        )
        .unwrap();
    }
    engine.refresh("t").unwrap();
    let n = |engine: &TantivyEngine| {
        let doc = engine.doc_get("t", &"a".to_string()).unwrap().unwrap();
        doc.source["n"].clone()
    };
    assert_eq!(n(&engine), json!(3));
    // No snapshot was taken, so the whole log is replayed.
    let left = crash(dir.path());
    assert_eq!(n(&open(left.path())), json!(3));
}

#[test]
fn a_delete_by_query_takes_the_counters_and_is_replayed_as_of_when_it_was_asked() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    engine.create_index(schema(1)).unwrap();
    let now = wagon_ingest::now_ms();
    for (id, n) in [("old", now - 60_000), ("new", now + 1_500)] {
        write(&engine, json!({"op": "index", "doc": {"id": id, "n": n}})).unwrap();
        like(&engine, id, 5);
    }
    // Older than now, which `new` will be by the time the log is replayed.
    let query = json!({"type": "script_filter", "query": everything(), "expr": "n < now()"});
    write(&engine, json!({"op": "delete_by_query", "query": query})).unwrap();
    assert_eq!(found(&engine, everything()), ["new"]);
    // The next document called `old` starts from nothing.
    assert_eq!(likes(&engine, "old"), json!(0));
    assert_eq!(likes(&engine, "new"), json!(5));

    let left = crash(dir.path());
    std::thread::sleep(Duration::from_millis(1_600));
    assert_eq!(found(&open(left.path()), everything()), ["new"]);
}

/// A backup keeps the name it was given, and `weekly` sorts after every
/// `snap-...` this node takes from then on.
#[test]
fn a_restored_backup_does_not_come_back_over_what_was_written_since() {
    let dir = tempfile::tempdir().unwrap();
    let (backups, scratch) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let repo: Repository = serde_json::from_value(json!({
        "name": "backups", "type": "fs", "settings": {"location": backups.path()}
    }))
    .unwrap();
    let engine = open(dir.path());
    engine.create_index(schema(1)).unwrap();
    put(&engine, "a", "x");
    engine.backup_to(&repo, "weekly", scratch.path()).unwrap();
    engine.delete_index("t").unwrap();
    engine
        .restore_from(&repo, "weekly", "t", scratch.path())
        .unwrap();
    for i in 0..20 {
        put(&engine, &format!("since{i}"), "x");
        engine.snapshot().unwrap();
    }
    let left = crash(dir.path());
    assert_eq!(found(&open(left.path()), everything()).len(), 21);
}

#[test]
fn a_delete_that_was_interrupted_is_finished() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    engine.create_index(schema(1)).unwrap();
    put(&engine, "a", "x");
    let left = crash(dir.path());
    let indices = left.path().join("indices");
    std::fs::rename(indices.join("t"), indices.join("t.deleted")).unwrap();

    let engine = open(left.path());
    let gone = engine.index_info("t");
    assert!(matches!(gone, Err(WagonError::IndexNotFound(_))));
    assert_eq!(std::fs::read_dir(&indices).unwrap().count(), 0);
    engine.create_index(schema(1)).unwrap();
    assert!(found(&engine, everything()).is_empty());
}

/// Deleting while merges run used to race with the files they create.
#[test]
fn an_index_can_be_deleted_under_load() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    for round in 0..5 {
        engine.create_index(schema(1)).unwrap();
        std::thread::scope(|scope| {
            for w in 0..4 {
                let engine = &engine;
                scope.spawn(move || {
                    for i in 0.. {
                        let doc = json!({"op": "index", "doc": {"id": format!("{w}-{i}")}});
                        match write(engine, doc).and_then(|_| engine.refresh("t")) {
                            Ok(()) => {}
                            Err(WagonError::IndexNotFound(_)) => return,
                            Err(e) => panic!("round {round}: {e}"),
                        }
                    }
                });
            }
            std::thread::sleep(Duration::from_millis(150));
            engine.delete_index("t").expect("delete");
        });
        assert!(!dir.path().join("indices/t").exists());
    }
}

/// With a routing field, a delete that names only an id goes to every shard.
/// It used to go after everything else in its request.
#[test]
fn a_batch_applies_in_the_order_it_was_sent() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    let mut schema = schema(3);
    schema.routing_field = Some("tag".into());
    engine.create_index(schema).unwrap();
    put(&engine, "a", "x");
    let ops = json!([
        {"op": "delete", "id": "a"},
        {"op": "index", "doc": {"id": "a", "tag": "y"}},
    ]);
    for ack in engine.apply_batch("t", serde_json::from_value(ops).unwrap()) {
        ack.expect("applied");
    }
    assert_eq!(found(&engine, everything()), ["a"]);
}

/// An index that is being opened again under new fields was missing from the
/// list of indices for as long as that took. A node asked to take over for
/// another just then answered that there was no such index.
#[test]
fn an_index_is_listed_while_fields_are_added_to_it() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    engine.create_index(schema(1)).unwrap();
    let name = schema(1).name;
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            for n in 0..10 {
                let added = vec![field(&format!("new{n}"), "keyword")];
                engine.add_fields(&name, added).unwrap();
            }
            done.store(true, std::sync::atomic::Ordering::Release);
        });
        while !done.load(std::sync::atomic::Ordering::Acquire) {
            assert_eq!(engine.list_indices().unwrap(), [name.as_str()]);
        }
    });
}
