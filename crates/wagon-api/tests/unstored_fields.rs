//! `stored: false` means the field does not come back.
//!
//! The mapping has carried a `stored` flag since the first release, its doc
//! comment has always read *"Returned in `_source`"*, and until this test it
//! decided nothing at all on the read path. The flag was accepted, recorded
//! in the mapping, echoed back by `GET /v1/indices/{index}` -- and then every
//! read handed back the whole stored body, unstored fields included.
//!
//! That is the worst shape for this particular bug. Someone marks a field
//! unstored precisely because they do not want it in a response -- a raw
//! address kept only so it can be matched on, a blob of imported text, a
//! column that exists to be searched and never to be shown -- and the server
//! agreed, in writing, and then returned it. Nothing in the response said so.
//!
//! The document store keeps the body whole on purpose: `_update` rebuilds a
//! document from it. So the flag is applied where bodies become responses,
//! and these tests pin all four of those places, because the previous
//! version of this file would have passed with any one of them fixed.

use std::collections::BTreeMap;
use wagon_api::engine::Engine;
use wagon_api::{EngineOptions, TantivyEngine};
use wagon_core::doc::Document;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema};
use wagon_core::{DocId, Query, SearchRequest, Value, WriteOp};

fn field(name: &str, ftype: FieldType, stored: bool) -> FieldDef {
    FieldDef {
        name: name.into(),
        ftype,
        stored,
        indexed: true,
        fast: false,
        multi: false,
    }
}

fn text() -> FieldType {
    FieldType::Text {
        analyzer: "standard".into(),
        positions: true,
        search_as_you_type: false,
    }
}

struct Fixture {
    engine: TantivyEngine,
    _dir: tempfile::TempDir,
}

/// `shown` comes back, `hidden` does not, and both are searchable.
fn open() -> Fixture {
    open_capped(None)
}

/// The same, with the document store bounded so records are evicted.
fn open_capped(cap: Option<usize>) -> Fixture {
    open_with(cap, 10)
}

fn open_with(cap: Option<usize>, commit_interval_ms: u64) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = TantivyEngine::open(EngineOptions {
        data_dir: dir.path().to_path_buf(),
        doc_cache_entries: cap,
        snapshot_interval: None,
        ..Default::default()
    })
    .expect("open engine");
    engine
        .create_index(IndexSchema {
            name: "t".into(),
            id_field: "id".into(),
            fields: vec![
                field("id", FieldType::Keyword { lowercase: false }, true),
                field("shown", text(), true),
                field("hidden", text(), false),
            ],
            counters: Vec::new(),
            analyzers: Vec::new(),
            streaming: None,
            commit_interval_ms,
            shards: 1,
            routing_field: None,
            shard_nodes: None,
            placement_version: 0,
        })
        .expect("create index");
    Fixture { engine, _dir: dir }
}

impl Fixture {
    fn write(&self, id: &str) {
        self.write_unrefreshed(id);
        self.engine.refresh("t").expect("refresh");
    }

    /// A write without the commit. Only the filler loop wants this: a
    /// commit per document turns a thousand of them into a minute.
    fn write_unrefreshed(&self, id: &str) {
        let mut fields = BTreeMap::new();
        fields.insert("id".into(), Value::Str(id.into()));
        fields.insert("shown".into(), Value::Str("public words".into()));
        // The id is in the unstored text so one document can be picked out
        // of a corpus by searching the field that is not supposed to come
        // back -- which is the only way to ask whether it is still there.
        fields.insert(
            "hidden".into(),
            Value::Str(format!("confidential words {id}")),
        );
        self.engine
            .apply(
                "t",
                WriteOp::Index {
                    doc: Document {
                        id: DocId::from(id.to_string()),
                        fields,
                    },
                    if_version: None,
                },
            )
            .unwrap_or_else(|e| panic!("write {id}: {e}"));
    }

    /// `Set` on a stored field: the unstored one is not mentioned at all.
    fn update_shown(&self, id: &str, to: &str) {
        self.engine
            .apply(
                "t",
                WriteOp::Update {
                    id: DocId::from(id.to_string()),
                    ops: vec![wagon_core::event::UpdateOp::Set {
                        field: "shown".into(),
                        value: Value::Str(to.into()),
                    }],
                    upsert: None,
                    if_version: None,
                },
            )
            .unwrap_or_else(|e| panic!("update {id}: {e}"));
        self.engine.refresh("t").expect("refresh");
    }

    fn search(&self, field: &str, text: &str) -> Vec<serde_json::Value> {
        let res = self
            .engine
            .search(
                &SearchRequest {
                    index: "t".into(),
                    query: Query::Match {
                        field: field.into(),
                        text: text.into(),
                        operator: None,
                        fuzziness: None,
                        boost: None,
                        minimum_should_match: None,
                        options: Default::default(),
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
                },
                None,
            )
            .expect("search");
        res.hits
            .into_iter()
            .map(|h| serde_json::to_value(h.source).unwrap_or(serde_json::Value::Null))
            .collect()
    }
}

fn keys(v: &serde_json::Value) -> Vec<String> {
    v.as_object()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

#[test]
fn an_unstored_field_is_searchable_but_not_returned() {
    let f = open();
    f.write("d1");

    // Searchable: this is the whole reason to index a field you do not
    // store, so a fix that simply stopped indexing it would be no fix.
    let hits = f.search("hidden", "confidential");
    assert_eq!(hits.len(), 1, "an unstored field stopped being searchable");

    // Not returned.
    assert_eq!(
        keys(&hits[0]),
        vec!["id".to_string(), "shown".to_string()],
        "a search hit returned an unstored field: {}",
        hits[0]
    );
}

#[test]
fn a_stored_field_still_comes_back() {
    // The non-vacuity check. Hiding every field would pass the test above.
    let f = open();
    f.write("d1");
    let hits = f.search("shown", "public");
    assert_eq!(hits.len(), 1);
    assert_eq!(
        hits[0]["shown"],
        serde_json::json!("public words"),
        "a stored field went missing: {}",
        hits[0]
    );
}

#[test]
fn doc_get_hides_it_too() {
    // A separate read path from search, and one that bypasses the funnel
    // the other three share: it reads the store directly.
    let f = open();
    f.write("d1");
    let got = f
        .engine
        .doc_get("t", &DocId::from("d1".to_string()))
        .expect("doc_get")
        .expect("found");
    assert_eq!(
        keys(&got.source),
        vec!["id".to_string(), "shown".to_string()],
        "GET _doc returned an unstored field: {}",
        got.source
    );
}

#[test]
fn doc_mget_hides_it_too() {
    let f = open();
    f.write("d1");
    f.write("d2");
    let got = f
        .engine
        .doc_mget(
            "t",
            &[DocId::from("d1".to_string()), DocId::from("d2".to_string())],
        )
        .expect("doc_mget");
    assert_eq!(got.len(), 2);
    for (n, rec) in got.iter().enumerate() {
        let rec = rec.as_ref().unwrap_or_else(|| panic!("slot {n} missing"));
        assert_eq!(
            keys(&rec.source),
            vec!["id".to_string(), "shown".to_string()],
            "_mget slot {n} returned an unstored field: {}",
            rec.source
        );
    }
}

#[test]
fn the_id_field_is_never_hidden() {
    // Marking the id unstored means "do not duplicate it", not "do not tell
    // me which document this is". Hiding it would leave a hit whose source
    // cannot be matched to its id.
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = TantivyEngine::open(EngineOptions {
        data_dir: dir.path().to_path_buf(),
        snapshot_interval: None,
        ..Default::default()
    })
    .expect("open engine");
    engine
        .create_index(IndexSchema {
            name: "u".into(),
            id_field: "id".into(),
            fields: vec![
                field("id", FieldType::Keyword { lowercase: false }, false),
                field("shown", text(), true),
            ],
            counters: Vec::new(),
            analyzers: Vec::new(),
            streaming: None,
            commit_interval_ms: 10,
            shards: 1,
            routing_field: None,
            shard_nodes: None,
            placement_version: 0,
        })
        .expect("create index");
    let mut fields = BTreeMap::new();
    fields.insert("id".into(), Value::Str("d1".into()));
    fields.insert("shown".into(), Value::Str("public words".into()));
    engine
        .apply(
            "u",
            WriteOp::Index {
                doc: Document {
                    id: DocId::from("d1".to_string()),
                    fields,
                },
                if_version: None,
            },
        )
        .expect("write");
    engine.refresh("u").expect("refresh");
    let got = engine
        .doc_get("u", &DocId::from("d1".to_string()))
        .expect("doc_get")
        .expect("found");
    assert_eq!(
        got.source["id"],
        serde_json::json!("d1"),
        "the id field was hidden: {}",
        got.source
    );
}

/// An update must not drop what it was never told about.
///
/// The read path hides an unstored field; the write path used to lose it.
/// `update_doc` read the document back from the index's *stored* fields, so
/// anything unstored was simply not in the document it reindexed -- the
/// update returned 200, the field stopped matching, and nothing said so. The
/// document store has held the whole body all along for exactly this reason;
/// the update just never read it.
#[test]
fn an_unstored_field_survives_an_update_of_another_field() {
    let f = open();
    f.write("d1");
    // The commit matters. Inside one commit window the writer answers from
    // its own uncommitted-write cache, which holds the whole document, so an
    // update that follows a write closely enough keeps the field by accident
    // -- which is how data loss that depends on commit timing gets missed.
    f.engine.refresh("t").expect("refresh");

    f.update_shown("d1", "other public words");

    let hits = f.search("hidden", "confidential");
    assert_eq!(
        hits.len(),
        1,
        "the unstored field stopped matching after an update of another field"
    );
    assert_eq!(
        keys(&hits[0]),
        vec!["id".to_string(), "shown".to_string()],
        "the update made the unstored field visible: {}",
        hits[0]
    );
    assert_eq!(
        hits[0]["shown"],
        serde_json::json!("other public words"),
        "the update did not take: {}",
        hits[0]
    );
}

/// The control: the update itself works, and on a stored field nothing here
/// is interesting. Without it, a fix that refused every update would pass the
/// test above by never changing anything.
#[test]
fn an_update_still_changes_what_it_was_asked_to_change() {
    let f = open();
    f.write("d1");
    f.engine.refresh("t").expect("refresh");
    f.update_shown("d1", "other public words");

    assert_eq!(
        f.search("shown", "public").len(),
        1,
        "the updated field is not searchable"
    );
    assert!(
        f.search("shown", "other").len() == 1,
        "the new value is not searchable, so the update did not reach the index"
    );
    let got = f
        .engine
        .doc_get("t", &DocId::from("d1".to_string()))
        .expect("doc_get")
        .expect("found");
    assert_eq!(
        got.source["shown"],
        serde_json::json!("other public words"),
        "the store did not see the update: {}",
        got.source
    );
    assert_eq!(
        keys(&got.source),
        vec!["id".to_string(), "shown".to_string()],
        "GET _doc returned the unstored field after an update: {}",
        got.source
    );
}

/// The same, with the store bounded and the record long since evicted.
///
/// A capped store is a cache over the index, and what it gives back on a
/// miss is what the update then modifies. Rebuilding it from typed stored
/// fields -- which is what hydration did -- hands the update exactly the
/// lossy copy that reading the store was meant to avoid, so this fix is two
/// halves and either one alone leaves a deployment losing the field.
#[test]
fn an_unstored_field_survives_an_update_after_eviction() {
    let f = open_capped(Some(64));
    f.write("d1");
    f.engine.refresh("t").expect("refresh");

    // Push the record out. The store is sharded sixty-four ways and evicts
    // a shard only when that shard is written to, so this takes a corpus
    // rather than a handful: a thousand writes miss `d1`'s shard with
    // probability (63/64)^1000, which is one in seven million. Each batch
    // is committed because eviction only releases what the index can
    // already answer for.
    for i in 0..1_000 {
        f.write_unrefreshed(&format!("filler-{i}"));
        if i % 250 == 0 {
            f.engine.refresh("t").expect("refresh");
        }
    }
    f.engine.refresh("t").expect("refresh");

    f.update_shown("d1", "other public words");

    assert_eq!(
        f.search("hidden", "d1").len(),
        1,
        "the unstored field was lost updating a document the store had evicted"
    );
    let got = f
        .engine
        .doc_get("t", &DocId::from("d1".to_string()))
        .expect("doc_get")
        .expect("found");
    assert_eq!(
        got.source["shown"],
        serde_json::json!("other public words"),
        "the update did not take: {}",
        got.source
    );
    assert_eq!(
        keys(&got.source),
        vec!["id".to_string(), "shown".to_string()],
        "the rebuilt body leaked the unstored field into a response: {}",
        got.source
    );
}

/// A search answers from the last commit, and a document deleted since is
/// still found. It comes back whole, because clients read `_source` of every
/// hit without asking whether it is there.
#[test]
fn a_document_deleted_since_the_last_refresh_is_found_with_its_source() {
    let f = open_with(None, 60_000);
    f.write("a");
    f.engine
        .apply(
            "t",
            WriteOp::Delete {
                id: DocId::from("a".to_string()),
                if_version: None,
            },
        )
        .expect("delete");
    let search: SearchRequest = serde_json::from_value(serde_json::json!({
        "index": "t", "query": {"type": "match_all"}
    }))
    .expect("request");
    let hits = f.engine.search(&search, None).expect("search").hits;
    assert_eq!(hits.len(), 1, "the delete is not committed yet");
    let source = hits[0].source.as_ref().expect("a hit without a _source");
    assert_eq!(source["shown"], Value::Str("public words".into()));
    assert!(!source.contains_key("hidden"), "{source:?}");
}
