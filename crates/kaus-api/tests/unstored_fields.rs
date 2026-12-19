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

use kaus_api::engine::Engine;
use kaus_api::{EngineOptions, TantivyEngine};
use kaus_core::doc::Document;
use kaus_core::schema::{FieldDef, FieldType, IndexSchema};
use kaus_core::{DocId, Query, SearchRequest, Value, WriteOp};
use std::collections::BTreeMap;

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
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = TantivyEngine::open(EngineOptions {
        data_dir: dir.path().to_path_buf(),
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
            commit_interval_ms: 10,
            shards: 1,
            routing_field: None,
            shard_nodes: None,
        })
        .expect("create index");
    Fixture { engine, _dir: dir }
}

impl Fixture {
    fn write(&self, id: &str) {
        let mut fields = BTreeMap::new();
        fields.insert("id".into(), Value::Str(id.into()));
        fields.insert("shown".into(), Value::Str("public words".into()));
        fields.insert("hidden".into(), Value::Str("confidential words".into()));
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
