//! What a follower refuses, and why.
//!
//! The whole of replication here is that exactly one node per index appends to
//! the log while the others read it. These cover the first half: that a
//! follower will not append, through every door a write can arrive at.
//!
//! The second half -- a follower actually seeing a leader's writes -- needs a
//! broker, and lives in the gated integration test beside this one.

use wagon_api::engine::Engine;
use wagon_api::{EngineOptions, Role, TantivyEngine};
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

fn engine(role: Role) -> (TantivyEngine, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = TantivyEngine::open(EngineOptions {
        data_dir: dir.path().to_path_buf(),
        snapshot_interval: None,
        role,
        ..Default::default()
    })
    .expect("open engine");
    engine
        .create_index(IndexSchema {
            streaming: None,
            analyzers: Vec::new(),
            name: "t".into(),
            id_field: "id".into(),
            fields: vec![keyword("id")],
            counters: Vec::new(),
            commit_interval_ms: 10,
            shards: 1,
            routing_field: None,
            shard_nodes: None,
            placement_version: 0,
        })
        .expect("create index");
    (engine, dir)
}

fn match_all() -> SearchRequest {
    SearchRequest {
        rerank: None,
        index: "t".into(),
        query: Query::MatchAll,
        from: 0,
        size: 10,
        sort: Vec::new(),
        collapse: None,
        aggs: Default::default(),
        source: Vec::new(),
        source_exclude: Vec::new(),
        params: Default::default(),
        timeout_ms: None,
        track_total_hits: false,
        routing: None,
        cursor: None,
        highlight: None,
        search_after: Vec::new(),
        post_filter: None,
    }
}

fn index(id: &str) -> WriteOp {
    let mut fields = std::collections::BTreeMap::new();
    fields.insert("id".to_string(), Value::Str(id.to_string()));
    WriteOp::Index {
        doc: Document {
            id: DocId::from(id.to_string()),
            fields,
        },
        if_version: None,
    }
}

#[test]
fn a_leader_accepts_a_write() {
    let (engine, _dir) = engine(Role::Leader);
    engine.apply("t", index("1")).expect("a leader writes");
}

#[test]
fn a_follower_refuses_a_write_and_says_where_to_send_it() {
    let (engine, _dir) = engine(Role::Follower);
    let err = engine.apply("t", index("1")).unwrap_err();
    let msg = format!("{err}");
    assert!(msg.contains("follower"), "{msg}");
    // An error that only says no leaves the caller guessing. This one names
    // the thing that does accept writes.
    assert!(msg.contains("leader"), "{msg}");
}

#[test]
fn a_follower_refuses_a_delete_too() {
    // Every write reaches the same place, which is why the guard is there and
    // not at the router: one per entry point is one that eventually gets
    // forgotten at an entry point.
    let (engine, _dir) = engine(Role::Follower);
    let err = engine
        .apply(
            "t",
            WriteOp::Delete {
                id: DocId::from("1".to_string()),
                if_version: None,
            },
        )
        .unwrap_err();
    assert!(format!("{err}").contains("follower"), "{err}");
}

#[test]
fn a_follower_still_serves_reads() {
    // Refusing writes must not look like a broken node. It answers searches,
    // and an empty index is a legitimate answer.
    let (engine, _dir) = engine(Role::Follower);
    let out = engine
        .search(&match_all(), None)
        .expect("a follower serves reads");
    assert_eq!(out.total, 0);
}

#[test]
fn a_follower_leaves_the_write_lock_alone() {
    // The refusal happens before the append/apply critical section, so a
    // refused write cannot block a read behind the write lock.
    let (engine, _dir) = engine(Role::Follower);
    for _ in 0..50 {
        assert!(engine.apply("t", index("1")).is_err());
    }
    let out = engine
        .search(&match_all(), None)
        .expect("still answering after fifty refusals");
    assert_eq!(out.total, 0);
}

// --- Epochs that outlive the process that took them -------------------
//
// An epoch is not persisted. The events stamped with it are. That asymmetry
// is the trap: a node that comes back unclaimed, replays its own
// higher-epoch events and then writes under no epoch at all will fence every
// one of those writes -- accepting them, answering 201, and discarding them.
// Silent, and indistinguishable from the index simply not working.

#[test]
fn a_single_writer_cannot_be_promoted() {
    // It is already the only writer, so there is nothing to take. Allowing it
    // lost data: see the test below for the shape of the loss.
    let (engine, _dir) = engine(Role::Leader);
    let err = engine.promote().unwrap_err();
    let msg = format!("{err}");
    assert!(msg.contains("only writer"), "{msg}");
    // The error has to point at the fix, not just refuse.
    assert!(msg.contains("--kafka-brokers"), "{msg}");
}

#[test]
fn a_single_writer_keeps_its_writes_across_a_restart() {
    // The regression this guards. Before promotion was refused on a node with
    // no shared log, this lost the second write with no error anywhere.
    let dir = tempfile::tempdir().expect("tempdir");
    let opts = || EngineOptions {
        data_dir: dir.path().to_path_buf(),
        snapshot_interval: None,
        node_id: "node-a".into(),
        ..Default::default()
    };

    {
        let engine = TantivyEngine::open(opts()).expect("open");
        engine
            .create_index(IndexSchema {
                streaming: None,
                analyzers: Vec::new(),
                name: "t".into(),
                id_field: "id".into(),
                fields: vec![keyword("id")],
                counters: Vec::new(),
                commit_interval_ms: 10,
                shards: 1,
                routing_field: None,
                shard_nodes: None,
                placement_version: 0,
            })
            .expect("create index");
        assert!(
            engine.promote().is_err(),
            "promotion should be refused here"
        );
        engine.apply("t", index("before")).expect("write");
        settle(&engine);
        assert_eq!(engine.search(&match_all(), None).expect("search").total, 1);
    }

    let engine = TantivyEngine::open(opts()).expect("reopen");
    engine.apply("t", index("after")).expect("write");
    settle(&engine);
    assert_eq!(
        engine.search(&match_all(), None).expect("search").total,
        2,
        "the write after the restart was accepted and discarded"
    );
}

/// Commit follows the schema's cadence, so a test that writes and reads in
/// the same microsecond sees nothing. Wait it out rather than assert into the
/// gap.
fn settle(engine: &TantivyEngine) {
    for _ in 0..200 {
        std::thread::sleep(std::time::Duration::from_millis(5));
        engine.commit_tick();
    }
}
