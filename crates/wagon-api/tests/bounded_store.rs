//! A capped document store, through the whole engine.
//!
//! The unit tests in `wagon-docstore` prove the cache evicts correctly and the
//! ones in `wagon-index` prove the version survives a round trip. Neither
//! proves the two are wired together, which is where this kind of thing
//! actually breaks: a document the store has dropped has to come back from
//! the index, with the right body and the right version, through the same
//! API a caller uses.

use std::collections::BTreeMap;
use wagon_api::engine::Engine;
use wagon_api::{EngineOptions, TantivyEngine};
use wagon_core::doc::Document;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema};
use wagon_core::{DocId, Query, SearchRequest, Value, WriteOp};

fn field(name: &str, ftype: FieldType) -> FieldDef {
    FieldDef {
        name: name.into(),
        ftype,
        stored: true,
        indexed: true,
        fast: true,
        multi: false,
    }
}

struct Fixture {
    engine: TantivyEngine,
    _dir: tempfile::TempDir,
}

fn schema() -> IndexSchema {
    IndexSchema {
        name: "t".into(),
        id_field: "id".into(),
        fields: vec![
            field("id", FieldType::Keyword { lowercase: false }),
            field("n", FieldType::I64),
            FieldDef {
                name: "body".into(),
                ftype: FieldType::Text {
                    analyzer: "standard".into(),
                    positions: true,
                    search_as_you_type: false,
                },
                stored: true,
                indexed: true,
                // Analysed text cannot be fast, and the engine says so.
                fast: false,
                multi: false,
            },
        ],
        counters: Vec::new(),
        analyzers: Vec::new(),
        streaming: None,
        commit_interval_ms: 10,
        shards: 1,
        routing_field: None,
        shard_nodes: None,
        placement_version: 0,
    }
}

fn engine_at(path: &std::path::Path, cap: Option<usize>) -> TantivyEngine {
    TantivyEngine::open(EngineOptions {
        data_dir: path.to_path_buf(),
        doc_cache_entries: cap,
        snapshot_interval: None,
        ..Default::default()
    })
    .expect("open engine")
}

fn open(cap: Option<usize>) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = engine_at(dir.path(), cap);
    engine.create_index(schema()).expect("create index");
    Fixture { engine, _dir: dir }
}

impl Fixture {
    fn write(&self, id: &str, n: i64) {
        self.write_if(id, n, None);
    }

    fn write_if(&self, id: &str, n: i64, if_version: Option<u64>) {
        let mut fields = BTreeMap::new();
        fields.insert("id".into(), Value::Str(id.into()));
        fields.insert("n".into(), Value::I64(n));
        fields.insert("body".into(), Value::Str(format!("document number {n}")));
        self.engine
            .apply(
                "t",
                WriteOp::Index {
                    doc: Document {
                        id: DocId::from(id.to_string()),
                        fields,
                    },
                    if_version,
                },
            )
            .unwrap_or_else(|e| panic!("write {id}: {e}"));
    }

    fn get(&self, id: &str) -> Option<(u64, serde_json::Value)> {
        self.engine
            .doc_get("t", &DocId::from(id.to_string()))
            .expect("doc_get")
            .map(|d| (d.version, d.source))
    }
}

/// Write far past the cap, committing as we go, so records really are evicted.
fn fill(f: &Fixture, n: usize) {
    for i in 0..n {
        f.write(&format!("doc-{i}"), i as i64);
        if i % 500 == 0 {
            f.engine.refresh("t").expect("refresh");
        }
    }
    f.engine.refresh("t").expect("refresh");
}

#[test]
fn an_evicted_document_still_reads_back_whole() {
    let f = open(Some(256));
    fill(&f, 4_000);

    // The earliest documents are long past the cap. Every one of them must
    // still come back, with the right body.
    for i in [0usize, 1, 7, 100, 999, 2_500] {
        let (_, source) = f
            .get(&format!("doc-{i}"))
            .unwrap_or_else(|| panic!("doc-{i} was evicted and never came back"));
        assert_eq!(
            source["n"], i as i64,
            "doc-{i} came back with the wrong body"
        );
        assert_eq!(
            source["body"],
            format!("document number {i}"),
            "doc-{i} lost a field on the way back"
        );
    }
}

#[test]
fn a_compare_and_set_works_against_an_evicted_document() {
    // The reason the version had to go into the index. If eviction lost it,
    // this is where the loss would show: a conditional write against a
    // document that is no longer resident.
    let f = open(Some(256));
    f.write("target", 1);
    f.write("target", 2);
    f.engine.refresh("t").expect("refresh");
    fill(&f, 4_000);

    let (version, _) = f.get("target").expect("target must come back");
    assert_eq!(version, 2, "the version did not survive eviction");

    // A conditional write at the wrong version must still be refused.
    let mut fields = BTreeMap::new();
    fields.insert("id".into(), Value::Str("target".into()));
    fields.insert("n".into(), Value::I64(99));
    let stale = f.engine.apply(
        "t",
        WriteOp::Index {
            doc: Document {
                id: DocId::from("target".to_string()),
                fields: fields.clone(),
            },
            if_version: Some(1),
        },
    );
    assert!(
        stale.is_err(),
        "a compare-and-set at a stale version was accepted against an \
         evicted document, which is the corruption this design exists to \
         prevent"
    );

    // And at the right version must still be accepted.
    f.write_if("target", 99, Some(2));
    let (version, source) = f.get("target").expect("target");
    assert_eq!(version, 3);
    assert_eq!(source["n"], 99);
}

#[test]
fn a_document_that_never_existed_is_still_absent() {
    // The miss path must not invent documents.
    let f = open(Some(256));
    fill(&f, 1_000);
    assert!(f.get("no-such-document").is_none());
}

#[test]
fn search_is_unaffected_by_eviction() {
    // Search reads the index, which eviction does not touch. Asserted
    // because "we changed the store and search broke" is the failure that
    // would matter most.
    let f = open(Some(256));
    fill(&f, 2_000);

    let total = f
        .engine
        .search(
            &SearchRequest {
                index: "t".into(),
                query: Query::Match {
                    field: "body".into(),
                    text: "document".into(),
                    operator: None,
                    fuzziness: None,
                    boost: None,
                    minimum_should_match: None,
                    options: Default::default(),
                },
                from: 0,
                size: 5,
                sort: Vec::new(),
                collapse: None,
                aggs: Default::default(),
                source: Vec::new(),
                source_exclude: Vec::new(),
                params: Default::default(),
                rerank: None,
                timeout_ms: None,
                track_total_hits: true,
                routing: None,
                cursor: None,
                highlight: None,
                search_after: Vec::new(),
                post_filter: None,
            },
            None,
        )
        .expect("search")
        .total;
    assert_eq!(total, 2_000, "search lost documents to eviction");
}

#[test]
fn without_a_cap_the_engine_is_unchanged() {
    let f = open(None);
    fill(&f, 1_000);
    for i in [0usize, 500, 999] {
        let (_, source) = f.get(&format!("doc-{i}")).expect("resident");
        assert_eq!(source["n"], i as i64);
    }
}

#[test]
fn an_unconditional_write_does_not_rewind_an_evicted_version() {
    // The quiet one. The compare-and-set failure above was loud -- a refused
    // write, visible immediately. This is the same bug with no error: a plain
    // write against an evicted record would have derived its version from a
    // store that no longer held it, numbering a fourth write as the first.
    // Nothing would have complained, and every later compare-and-set against
    // that document would have been deciding on a fiction.
    let f = open(Some(256));
    f.write("target", 1);
    f.write("target", 2);
    f.write("target", 3);
    f.engine.refresh("t").expect("refresh");
    fill(&f, 4_000);

    // No `if_version`: nothing here can fail loudly.
    f.write("target", 4);
    let (version, source) = f.get("target").expect("target");
    assert_eq!(
        version, 4,
        "the version rewound across an eviction: a write derived its number \
         from a store that no longer held the record"
    );
    assert_eq!(source["n"], 4);
}

#[test]
fn a_deleted_document_stays_deleted_after_eviction_pressure() {
    // A delete removes the record; the miss path must not resurrect it from
    // the index, which still holds the document until the segment merges.
    let f = open(Some(256));
    f.write("gone", 1);
    f.engine.refresh("t").expect("refresh");
    f.engine
        .apply(
            "t",
            WriteOp::Delete {
                id: DocId::from("gone".to_string()),
                if_version: None,
            },
        )
        .expect("delete");
    f.engine.refresh("t").expect("refresh");
    fill(&f, 2_000);

    assert!(
        f.get("gone").is_none(),
        "a deleted document came back from the index through the miss path"
    );
}

#[test]
fn a_snapshot_is_still_taken_and_restored_under_a_cap() {
    // The gap a live server found, not a unit test.
    //
    // `persist` refusing on a bounded store is right, but the snapshot path
    // was calling it and propagating the error -- which abandoned the whole
    // snapshot, index included, *after* the index had already been written.
    // A memory setting had quietly become a durability regression: a server
    // with a cap set published no snapshots at all. The snapshot path now
    // asks whether the store needs snapshotting and skips it when it is a
    // cache over the index that the same snapshot is writing.
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let f = Fixture {
            engine: engine_at(dir.path(), Some(256)),
            _dir: tempfile::tempdir().expect("placeholder; this test owns its own dir"),
        };
        f.engine.create_index(schema()).expect("create index");
        fill(&f, 3_000);
        // The snapshot a server takes on shutdown.
        f.engine
            .snapshot()
            .expect("a snapshot must still succeed under a cap");
    }

    // Reopen from it, with the document store starting empty.
    let engine = engine_at(dir.path(), Some(256));
    for i in [0usize, 1, 1_500, 2_999] {
        let got = engine
            .doc_get("t", &DocId::from(format!("doc-{i}")))
            .expect("doc_get")
            .unwrap_or_else(|| panic!("doc-{i} did not survive snapshot and restart"));
        assert_eq!(got.source["n"], i as i64, "doc-{i} came back wrong");
        assert_eq!(got.version, 1, "doc-{i} lost its version across a restart");
    }
}

#[test]
fn a_multi_get_of_evicted_documents_returns_them_all() {
    // `doc_get` was given a fallback to the index and `doc_mget` was not --
    // the same bug twice, in two methods that answer the same question.
    // A multi-get is how a client fetches a page of results, so this would
    // have shown up as nulls scattered through an otherwise fine response.
    let f = open(Some(256));
    fill(&f, 4_000);

    let ids: Vec<DocId> = [0usize, 1, 500, 2_000, 3_999]
        .iter()
        .map(|i| DocId::from(format!("doc-{i}")))
        .collect();
    let got = f.engine.doc_mget("t", &ids).expect("doc_mget");

    assert_eq!(got.len(), ids.len());
    for (slot, doc) in got.iter().enumerate() {
        let doc = doc
            .as_ref()
            .unwrap_or_else(|| panic!("{} came back null from a multi-get", ids[slot]));
        assert_eq!(doc.id, ids[slot], "a multi-get reordered its answers");
    }

    // And an id that does not exist must still be a null, in its own slot.
    let mixed = vec![
        DocId::from("doc-7".to_string()),
        DocId::from("no-such-doc".to_string()),
        DocId::from("doc-8".to_string()),
    ];
    let got = f.engine.doc_mget("t", &mixed).expect("doc_mget");
    assert!(got[0].is_some(), "doc-7 should be found");
    assert!(got[1].is_none(), "a missing id must stay missing");
    assert!(got[2].is_some(), "doc-8 should be found");
}

/// Search a bounded index and get the hits back with `_source` filled.
fn search_hits(f: &Fixture, text: &str, size: usize) -> Vec<wagon_core::search::Hit> {
    f.engine
        .search(
            &SearchRequest {
                index: "t".into(),
                query: Query::Match {
                    field: "body".into(),
                    text: text.into(),
                    operator: None,
                    fuzziness: None,
                    boost: None,
                    minimum_should_match: None,
                    options: Default::default(),
                },
                from: 0,
                size,
                sort: Vec::new(),
                collapse: None,
                aggs: Default::default(),
                source: Vec::new(),
                source_exclude: Vec::new(),
                params: Default::default(),
                rerank: None,
                timeout_ms: None,
                track_total_hits: true,
                routing: None,
                cursor: None,
                highlight: None,
                search_after: Vec::new(),
                post_filter: None,
            },
            None,
        )
        .expect("search")
        .hits
}

#[test]
fn search_hits_carry_their_source_after_eviction() {
    // The fourth place this bug lives. `_source` is filled from the document
    // store after the index has chosen the hits, so without a fallback a
    // search over a bounded index returns the right documents with their
    // bodies missing -- a result that looks like a search bug and is not.
    let f = open(Some(256));
    fill(&f, 4_000);

    let hits = search_hits(&f, "document", 20);
    assert_eq!(hits.len(), 20, "the index still finds them");
    for hit in &hits {
        assert!(
            hit.source.is_some(),
            "hit {} came back with no _source: the store missed and nothing \
             rebuilt it from the index",
            hit.id
        );
    }
}

#[test]
fn highlights_survive_eviction() {
    // Same store read, different caller: the highlighter needs the text, and
    // gets it from the document store rather than the index.
    let f = open(Some(256));
    fill(&f, 4_000);

    let hits = f
        .engine
        .search(
            &SearchRequest {
                index: "t".into(),
                query: Query::Match {
                    field: "body".into(),
                    text: "document".into(),
                    operator: None,
                    fuzziness: None,
                    boost: None,
                    minimum_should_match: None,
                    options: Default::default(),
                },
                from: 0,
                size: 5,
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
                search_after: Vec::new(),
                post_filter: None,
                highlight: Some(wagon_core::search::Highlight {
                    fields: [(
                        "body".to_string(),
                        wagon_core::search::HighlightField {
                            fragment_size: None,
                        },
                    )]
                    .into_iter()
                    .collect(),
                    pre_tag: "<em>".into(),
                    post_tag: "</em>".into(),
                }),
            },
            None,
        )
        .expect("search")
        .hits;

    assert!(!hits.is_empty());
    for hit in &hits {
        assert!(
            !hit.highlight.is_empty(),
            "hit {} came back with no highlight: the highlighter reads the \
             document store and found nothing there",
            hit.id
        );
    }
}

#[test]
fn source_is_byte_identical_whether_or_not_a_document_is_resident() {
    // The subtlest failure of the lot, and the one a live server found.
    //
    // A document rebuilt from the index's typed fields is not the document
    // that was written. A field that *may* hold an array -- which is every
    // field in a mapping imported from OpenSearch, because OpenSearch never
    // says -- comes back as a one-element array when a scalar went in. So
    // `_source` changed shape depending on whether the document happened to
    // still be cached: `"body": "..."` resident, `"body": ["..."]` evicted.
    //
    // A response that depends on cache state is not an answer, and no client
    // could be written against it. The index keeps the verbatim body now.
    let resident = open(None);
    let evicted = open(Some(128));
    for f in [&resident, &evicted] {
        fill(f, 2_000);
    }

    for i in [0usize, 1, 999, 1_999] {
        let id = format!("doc-{i}");
        let a = resident.get(&id).expect("resident").1;
        let b = evicted.get(&id).expect("evicted").1;
        assert_eq!(
            a, b,
            "doc-{i} came back differently depending on whether it was cached"
        );
        assert!(
            a["body"].is_string(),
            "a scalar was written and something turned it into {}",
            a["body"]
        );
    }
}

#[test]
fn an_evicted_document_that_was_updated_still_reads_back() {
    // `_update` used to reindex through `index_doc`, which writes neither
    // the version nor the verbatim body into the index -- the two things
    // eviction depends on to rebuild a record. So a document was rebuildable
    // until the first time it was updated and unrebuildable afterwards, and
    // the failure surfaced at a later, unrelated read:
    //
    //     document `target` was evicted from the store and the index holds
    //     no version for it, so it predates the version column
    //
    // An update is a whole-document write and now writes both, as an
    // ordinary index does.
    let f = open(Some(256));
    f.write("target", 1);
    f.engine.refresh("t").expect("refresh");
    f.engine
        .apply(
            "t",
            WriteOp::Update {
                id: DocId::from("target".to_string()),
                ops: vec![wagon_core::event::UpdateOp::Set {
                    field: "n".into(),
                    value: Value::I64(7),
                }],
                upsert: None,
                if_version: None,
            },
        )
        .expect("update");
    f.engine.refresh("t").expect("refresh");
    fill(&f, 4_000);

    let (version, source) = f
        .get("target")
        .expect("an updated document must survive eviction");
    assert_eq!(source["n"], 7, "the update was lost across an eviction");
    assert_eq!(
        version, 2,
        "the version did not survive an update followed by an eviction"
    );
}
