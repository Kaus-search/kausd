//! Booting over an index directory a previous run did not fsync.
//!
//! Commits are `wagon_index::Durability::OnDemand` by default, which means a
//! commit makes documents visible and does not put them on the platter. What
//! makes that safe is that the live index directory is never the record of
//! anything: a boot restores the newest snapshot over it, and a boot with no
//! snapshot replays the log from offset zero. A directory left unsynced
//! carries a marker saying so and is discarded before either happens.
//!
//! These tests are about the *order* of those three steps, which is where the
//! mechanism can be subtly and expensively wrong — a discard that ran after
//! the restore would throw away files that had just been proven durable and
//! then replay from a checkpoint that covers them, leaving an empty index and
//! no error anywhere.
//!
//! What these cannot test is a power cut. `crates/wagon-server/tests/crash_recovery.rs`
//! writes one consequence of one by hand; `scripts/power-loss-test.py` cuts
//! the virtual power under a VM, which is the only honest check.

use std::collections::BTreeMap;
use std::path::Path;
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
        fields: vec![keyword("id")],
        counters: Vec::new(),
        commit_interval_ms: 10,
        shards: 1,
        routing_field: None,
        shard_nodes: None,
        placement_version: 0,
    }
}

fn opts(dir: &Path, durability: wagon_index::Durability) -> EngineOptions {
    EngineOptions {
        data_dir: dir.to_path_buf(),
        // Nothing on a timer: every snapshot in these tests is taken by hand,
        // so "there is a snapshot" is a fact about the test and not a race.
        snapshot_interval: None,
        index_durability: durability,
        ..Default::default()
    }
}

fn doc(id: &str) -> WriteOp {
    let mut fields = BTreeMap::new();
    fields.insert("id".to_string(), Value::Str(id.to_string()));
    WriteOp::Index {
        doc: Document {
            id: DocId::from(id.to_string()),
            fields,
        },
        if_version: None,
    }
}

fn write(engine: &TantivyEngine, n: usize) {
    let ops: Vec<WriteOp> = (0..n).map(|i| doc(&format!("d{i:04}"))).collect();
    for result in engine.apply_batch("t", ops) {
        result.expect("write");
    }
}

fn found(engine: &TantivyEngine) -> usize {
    engine.refresh("t").expect("refresh");
    let mut req: SearchRequest = serde_json::from_value(serde_json::json!({
        "index": "t", "size": 10_000
    }))
    .expect("request");
    req.query = Query::MatchAll;
    engine.search(&req, None).expect("search").hits.len()
}

/// The marker a shard leaves behind while it is committing without fsyncing.
fn marker(dir: &Path) -> std::path::PathBuf {
    wagon_index::unsynced_marker(&dir.join("indices").join("t").join("index"))
}

#[test]
fn a_restarted_node_discards_the_unsynced_directory_and_replays_the_log() {
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let engine =
            TantivyEngine::open(opts(dir.path(), wagon_index::Durability::OnDemand)).expect("open");
        engine.create_index(schema()).expect("create");
        write(&engine, 500);
        assert_eq!(found(&engine), 500);
        assert!(
            marker(dir.path()).exists(),
            "a shard committing without fsyncing must say so on disk"
        );
        // No shutdown and no snapshot: dropped, as a killed process drops it.
    }

    let engine =
        TantivyEngine::open(opts(dir.path(), wagon_index::Durability::OnDemand)).expect("reopen");
    assert_eq!(
        engine.recovered().discarded_unsynced,
        1,
        "the unsynced directory should have been thrown away"
    );
    assert_eq!(
        found(&engine),
        500,
        "the log did not put back what the discard threw away"
    );
}

/// The ordering guard, and the reason this file exists.
///
/// A snapshot's files *were* fsynced — the snapshotter syncs the whole staged
/// tree before it publishes it — so a directory restored from one is
/// trustworthy whatever the marker beside it says about the run that made it.
/// Discarding after the restore would delete exactly those files and then
/// replay from a checkpoint that already covers them, which is an index that
/// comes back empty with nothing logged as an error.
#[test]
fn a_directory_restored_from_a_snapshot_is_not_discarded() {
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let engine =
            TantivyEngine::open(opts(dir.path(), wagon_index::Durability::OnDemand)).expect("open");
        engine.create_index(schema()).expect("create");
        write(&engine, 500);
        engine.snapshot().expect("snapshot");
        assert!(
            marker(dir.path()).exists(),
            "the shard kept committing on demand, so the marker is still there"
        );
    }

    let engine =
        TantivyEngine::open(opts(dir.path(), wagon_index::Durability::OnDemand)).expect("reopen");
    assert_eq!(engine.recovered().snapshots_restored, 1);
    assert_eq!(
        found(&engine),
        500,
        "the restored snapshot was discarded, and the log had already been \
         checkpointed past the writes it held"
    );
}

#[test]
fn every_commit_writes_no_marker_and_discards_nothing() {
    // The escape hatch has to be a real one: an operator who sets
    // `--index-sync every-commit` gets Tantivy's own behaviour, which means
    // the directory is never condemned and never thrown away.
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let engine = TantivyEngine::open(opts(dir.path(), wagon_index::Durability::EveryCommit))
            .expect("open");
        engine.create_index(schema()).expect("create");
        write(&engine, 100);
        assert_eq!(found(&engine), 100);
        assert!(!marker(dir.path()).exists());
    }

    let engine = TantivyEngine::open(opts(dir.path(), wagon_index::Durability::EveryCommit))
        .expect("reopen");
    assert_eq!(engine.recovered().discarded_unsynced, 0);
    assert_eq!(found(&engine), 100);
}
