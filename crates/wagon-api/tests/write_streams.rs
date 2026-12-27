//! Several write streams over one index.
//!
//! A stream is a log, a writer and an apply gate. Writes are routed to one by
//! hashing the document id, so streams run without waiting on each other while
//! a single document's history stays in one place and in order. Everything
//! underneath -- the Tantivy index, the document store, the counters -- is
//! shared, which is what keeps searching and scoring out of it entirely.
//!
//! What these tests are watching for is the ways that can go wrong: a document
//! lost because its stream was not replayed, two writes to one document landing
//! out of order, an operation that spans streams slipping between them, and an
//! index opened under a stream count its logs were not written with.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use wagon_api::engine::Engine;
use wagon_api::{EngineOptions, TantivyEngine};
use wagon_core::doc::Document;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema};
use wagon_core::{DocId, Query, SearchRequest, Value, WriteOp};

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

fn schema() -> IndexSchema {
    IndexSchema {
        streaming: None,
        analyzers: Vec::new(),
        name: "t".into(),
        id_field: "id".into(),
        fields: vec![keyword("id"), keyword("grp"), keyword("state")],
        counters: Vec::new(),
        commit_interval_ms: 10,
        shards: 1,
        routing_field: None,
        shard_nodes: None,
        placement_version: 0,
    }
}

fn opts(dir: &Path, streams: usize) -> EngineOptions {
    EngineOptions {
        data_dir: dir.to_path_buf(),
        snapshot_interval: None,
        write_streams: streams,
        ..Default::default()
    }
}

fn doc(id: &str, state: &str) -> WriteOp {
    let mut fields = BTreeMap::new();
    fields.insert("id".to_string(), Value::Str(id.to_string()));
    fields.insert("grp".to_string(), Value::Str("all".to_string()));
    fields.insert("state".to_string(), Value::Str(state.to_string()));
    WriteOp::Index {
        doc: Document {
            id: DocId::from(id.to_string()),
            fields,
        },
        if_version: None,
    }
}

fn ids_matching(engine: &TantivyEngine, query: Query) -> Vec<String> {
    engine.refresh("t").expect("refresh");
    let mut req: SearchRequest = serde_json::from_value(serde_json::json!({
        "index": "t", "size": 10_000
    }))
    .expect("request");
    req.query = query;
    let res = engine.search(&req, None).expect("search");
    let mut ids: Vec<String> = res.hits.into_iter().map(|h| h.id.to_string()).collect();
    ids.sort();
    ids
}

fn all_ids(engine: &TantivyEngine) -> Vec<String> {
    ids_matching(engine, Query::MatchAll)
}

fn names(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("d{i:04}")).collect()
}

#[test]
fn every_document_arrives_however_many_streams_there_are() {
    for streams in [1usize, 2, 8] {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine = TantivyEngine::open(opts(dir.path(), streams)).expect("open");
        engine.create_index(schema()).expect("create");

        let ops: Vec<WriteOp> = names(500).iter().map(|id| doc(id, "new")).collect();
        for result in engine.apply_batch("t", ops) {
            result.expect("write");
        }

        assert_eq!(
            all_ids(&engine),
            names(500),
            "with {streams} streams, some documents did not arrive"
        );
    }
}

#[test]
fn one_documents_writes_stay_in_order() {
    // Index then overwrite, in one run, for many documents at once. If the two
    // writes to a document could land in either order, some documents would
    // come out of this still saying "first".
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = TantivyEngine::open(opts(dir.path(), 8)).expect("open");
    engine.create_index(schema()).expect("create");

    let mut ops = Vec::new();
    for id in names(300) {
        ops.push(doc(&id, "first"));
        ops.push(doc(&id, "second"));
    }
    for result in engine.apply_batch("t", ops) {
        result.expect("write");
    }

    let stale = ids_matching(
        &engine,
        Query::Term {
            field: "state".into(),
            value: Value::Str("first".into()),
            case_insensitive: false,
        },
    );
    assert!(
        stale.is_empty(),
        "{} documents kept the earlier of two writes: {:?}",
        stale.len(),
        &stale[..stale.len().min(5)]
    );
    assert_eq!(
        ids_matching(
            &engine,
            Query::Term {
                field: "state".into(),
                value: Value::Str("second".into()),
                case_insensitive: false,
            }
        ),
        names(300)
    );
}

#[test]
fn a_restart_replays_every_stream() {
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let engine = TantivyEngine::open(opts(dir.path(), 8)).expect("open");
        engine.create_index(schema()).expect("create");
        let ops: Vec<WriteOp> = names(400).iter().map(|id| doc(id, "new")).collect();
        for result in engine.apply_batch("t", ops) {
            result.expect("write");
        }
        // No snapshot and no clean shutdown: everything has to come back from
        // the logs, which is the case where a forgotten stream shows up.
    }
    let engine = TantivyEngine::open(opts(dir.path(), 8)).expect("reopen");
    assert_eq!(
        all_ids(&engine),
        names(400),
        "a restart lost documents, so a stream's log was not replayed"
    );
}

#[test]
fn a_snapshot_and_restore_covers_every_stream() {
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let engine = TantivyEngine::open(opts(dir.path(), 4)).expect("open");
        engine.create_index(schema()).expect("create");
        let ops: Vec<WriteOp> = names(200).iter().map(|id| doc(id, "new")).collect();
        for result in engine.apply_batch("t", ops) {
            result.expect("write");
        }
        engine.snapshot().expect("snapshot");
        // More writes after the snapshot, so the restore has to replay the
        // tail of all four logs on top of it.
        let more: Vec<WriteOp> = (200..260)
            .map(|i| doc(&format!("d{i:04}"), "new"))
            .collect();
        for result in engine.apply_batch("t", more) {
            result.expect("write");
        }
    }
    let engine = TantivyEngine::open(opts(dir.path(), 4)).expect("reopen");
    assert_eq!(all_ids(&engine), names(260));
}

#[test]
fn an_operation_that_spans_streams_still_works() {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = TantivyEngine::open(opts(dir.path(), 8)).expect("open");
    engine.create_index(schema()).expect("create");

    let mut ops: Vec<WriteOp> = names(200).iter().map(|id| doc(id, "keep")).collect();
    for i in 200..300 {
        ops.push(doc(&format!("d{i:04}"), "drop"));
    }
    for result in engine.apply_batch("t", ops) {
        result.expect("write");
    }
    engine.refresh("t").expect("refresh");

    // The documents to delete are spread over every stream, so this cannot be
    // served by one of them.
    engine
        .apply(
            "t",
            WriteOp::DeleteByQuery {
                query: Query::Term {
                    field: "state".into(),
                    value: Value::Str("drop".into()),
                    case_insensitive: false,
                },
            },
        )
        .expect("delete by query");

    assert_eq!(all_ids(&engine), names(200));
}

#[test]
fn deletes_find_their_documents_across_streams() {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = TantivyEngine::open(opts(dir.path(), 8)).expect("open");
    engine.create_index(schema()).expect("create");

    let ops: Vec<WriteOp> = names(100).iter().map(|id| doc(id, "new")).collect();
    for result in engine.apply_batch("t", ops) {
        result.expect("write");
    }
    // A delete is routed by the same hash as the write that created it, or it
    // would be appended to a log that knows nothing about the document.
    let deletes: Vec<WriteOp> = names(100)
        .iter()
        .take(40)
        .map(|id| WriteOp::Delete {
            id: DocId::from(id.clone()),
            if_version: None,
        })
        .collect();
    for result in engine.apply_batch("t", deletes) {
        result.expect("delete");
    }

    assert_eq!(all_ids(&engine), names(100)[40..].to_vec());
}

#[test]
fn opening_with_a_different_stream_count_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let engine = TantivyEngine::open(opts(dir.path(), 4)).expect("open");
        engine.create_index(schema()).expect("create");
        engine.apply("t", doc("d0000", "new")).expect("write");
    }
    // Reading four streams' logs as though there were eight would hash some
    // documents into a log that does not hold them: part of a document's past
    // would replay and part would not.
    let err = TantivyEngine::open(opts(dir.path(), 8))
        .err()
        .expect("opening with the wrong stream count must be refused");
    assert!(
        err.to_string().contains("write stream"),
        "unexpected error: {err}"
    );

    let err = TantivyEngine::open(opts(dir.path(), 1))
        .err()
        .expect("collapsing to one stream must be refused too");
    assert!(err.to_string().contains("write stream"), "{err}");

    // The count it was written with still opens.
    let engine = TantivyEngine::open(opts(dir.path(), 4)).expect("reopen at four");
    assert_eq!(all_ids(&engine), vec!["d0000".to_string()]);
}

#[test]
fn a_single_stream_index_keeps_its_old_layout() {
    // One stream must still write `wal/`, so an index made by a build without
    // streams opens here and one made here opens there.
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = TantivyEngine::open(opts(dir.path(), 1)).expect("open");
    engine.create_index(schema()).expect("create");
    engine.apply("t", doc("d0000", "new")).expect("write");
    drop(engine);

    let wal = dir.path().join("indices").join("t").join("wal");
    assert!(wal.is_dir(), "a single-stream index must still use wal/");
    assert!(
        !dir.path().join("indices").join("t").join("wal-0").exists(),
        "a single-stream index must not leave a numbered log behind"
    );
}

#[test]
fn several_streams_write_at_the_same_time() {
    // The point of the whole arrangement: writes from several threads at once,
    // all landing. Run against one stream too, because the test should pass
    // either way -- what differs is how long it takes, not what ends up there.
    for streams in [1usize, 8] {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine = Arc::new(TantivyEngine::open(opts(dir.path(), streams)).expect("open"));
        engine.create_index(schema()).expect("create");

        std::thread::scope(|s| {
            for t in 0..8 {
                let engine = Arc::clone(&engine);
                s.spawn(move || {
                    let ops: Vec<WriteOp> = (0..100)
                        .map(|i| doc(&format!("d{:04}", t * 100 + i), "new"))
                        .collect();
                    for result in engine.apply_batch("t", ops) {
                        result.expect("write");
                    }
                });
            }
        });

        assert_eq!(
            all_ids(&engine),
            names(800),
            "with {streams} streams, concurrent writers lost documents"
        );
    }
}

#[test]
fn documents_deleted_by_query_do_not_come_back_after_a_restart() {
    // Recovery replays the streams one after another, not interleaved. A
    // delete_by_query recorded in one stream only would therefore run before
    // the other streams had replayed the documents it was meant to delete,
    // and they would be back when the index came up. The record has to be in
    // every stream's history.
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let engine = TantivyEngine::open(opts(dir.path(), 8)).expect("open");
        engine.create_index(schema()).expect("create");

        // Write the doomed documents first, across every stream.
        let doomed: Vec<WriteOp> = (0..200).map(|i| doc(&format!("d{i:04}"), "drop")).collect();
        for result in engine.apply_batch("t", doomed) {
            result.expect("write");
        }
        engine.refresh("t").expect("refresh");

        engine
            .apply(
                "t",
                WriteOp::DeleteByQuery {
                    query: Query::Term {
                        field: "state".into(),
                        value: Value::Str("drop".into()),
                        case_insensitive: false,
                    },
                },
            )
            .expect("delete by query");

        // And some after it, which must survive.
        let keep: Vec<WriteOp> = (200..260)
            .map(|i| doc(&format!("d{i:04}"), "keep"))
            .collect();
        for result in engine.apply_batch("t", keep) {
            result.expect("write");
        }
        assert_eq!(
            all_ids(&engine),
            names(260)[200..].to_vec(),
            "before restart"
        );
    }

    let engine = TantivyEngine::open(opts(dir.path(), 8)).expect("reopen");
    assert_eq!(
        all_ids(&engine),
        names(260)[200..].to_vec(),
        "a restart brought deleted documents back"
    );
}

#[test]
fn an_update_sees_the_write_it_follows_even_before_a_commit() {
    // The index keeps the documents written since the last commit in a map so
    // that a read-modify-write sees its own uncommitted write. That map is
    // sharded by document id; shard a document one way on write and another
    // on read and the update would read the committed index instead, find
    // nothing, and quietly drop the field it was meant to change.
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = TantivyEngine::open(opts(dir.path(), 8)).expect("open");
    engine.create_index(schema()).expect("create");

    let mut ops = Vec::new();
    for id in names(300) {
        ops.push(doc(&id, "first"));
        ops.push(WriteOp::Update {
            id: DocId::from(id.clone()),
            ops: vec![wagon_core::UpdateOp::Set {
                field: "state".into(),
                value: Value::Str("updated".into()),
            }],
            upsert: None,
            if_version: None,
        });
    }
    for result in engine.apply_batch("t", ops) {
        result.expect("write");
    }

    // Every document must have both the field the update set and the field
    // only the original write had: an update that read nothing would have
    // written a document with just `state`.
    assert_eq!(
        ids_matching(
            &engine,
            Query::Term {
                field: "state".into(),
                value: Value::Str("updated".into()),
                case_insensitive: false,
            }
        ),
        names(300),
        "an update did not take"
    );
    assert_eq!(
        ids_matching(
            &engine,
            Query::Term {
                field: "grp".into(),
                value: Value::Str("all".into()),
                case_insensitive: false,
            }
        ),
        names(300),
        "an update lost the fields of the write it followed"
    );
}
