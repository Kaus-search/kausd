//! Streaming indexes: stored, not inverted, scanned a slice at a time.
//!
//! The issue that asked for this named the trap: "ranking and grouping have
//! to work the same way in both modes or the feature is a trap". So the
//! central test here does not check streaming mode against hand-written
//! expectations — it builds the *same corpus twice*, once streaming and once
//! normal, and asserts the two answer identically.

use std::collections::BTreeMap;
use wagon_api::engine::Engine;
use wagon_api::{EngineOptions, TantivyEngine};
use wagon_core::doc::Document;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema};
use wagon_core::search::{Aggregation, SortKey};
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

fn number(name: &str) -> FieldDef {
    FieldDef {
        name: name.into(),
        ftype: FieldType::I64,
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

fn open(streaming: Option<&str>) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = TantivyEngine::open(EngineOptions {
        data_dir: dir.path().to_path_buf(),
        snapshot_interval: None,
        ..Default::default()
    })
    .expect("open engine");
    engine
        .create_index(IndexSchema {
            name: "mail".into(),
            id_field: "id".into(),
            fields: vec![
                keyword("id"),
                keyword("owner"),
                text("subject"),
                number("size"),
            ],
            counters: Vec::new(),
            analyzers: Vec::new(),
            streaming: streaming.map(str::to_string),
            commit_interval_ms: 10,
            shards: 1,
            routing_field: None,
            shard_nodes: None,
            placement_version: 0,
        })
        .expect("create index");
    Fixture { engine, _dir: dir }
}

/// Three mailboxes. `ada` has four messages, two of which mention "invoice".
fn corpus(streaming: Option<&str>) -> Fixture {
    let f = open(streaming);
    for (id, owner, subject, size) in [
        ("1", "ada", "invoice for March", 120),
        ("2", "ada", "lunch on Tuesday", 40),
        ("3", "ada", "invoice reminder", 200),
        ("4", "ada", "holiday photos", 900),
        ("5", "bob", "invoice for April", 130),
        ("6", "bob", "server is down", 10),
        ("7", "cy", "invoice attached", 75),
    ] {
        f.write(id, owner, subject, size);
    }
    f
}

impl Fixture {
    fn write(&self, id: &str, owner: &str, subject: &str, size: i64) {
        let mut fields = BTreeMap::new();
        fields.insert("id".into(), Value::Str(id.into()));
        fields.insert("owner".into(), Value::Str(owner.into()));
        fields.insert("subject".into(), Value::Str(subject.into()));
        fields.insert("size".into(), Value::I64(size));
        self.engine
            .apply(
                "mail",
                WriteOp::Index {
                    doc: Document {
                        id: DocId::from(id.to_string()),
                        fields,
                    },
                    if_version: None,
                },
            )
            .unwrap_or_else(|e| panic!("write {id}: {e}"));
        self.engine.refresh("mail").expect("refresh");
    }

    fn request(&self, query: Query) -> SearchRequest {
        SearchRequest {
            index: "mail".into(),
            query,
            from: 0,
            size: 20,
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
        }
    }

    fn ids(&self, req: &SearchRequest) -> Vec<String> {
        let mut out: Vec<String> = self
            .engine
            .search(req, None)
            .unwrap_or_else(|e| panic!("search: {e}"))
            .hits
            .into_iter()
            .map(|h| h.id.to_string())
            .collect();
        out.sort();
        out
    }
}

/// `owner = ada AND subject matches "invoice"`.
fn adas_invoices() -> Query {
    Query::Bool {
        must: vec![Query::Match {
            field: "subject".into(),
            text: "invoice".into(),
            operator: None,
            fuzziness: None,
            boost: None,
            minimum_should_match: None,
            options: Default::default(),
        }],
        filter: vec![Query::Term {
            field: "owner".into(),
            value: Value::Str("ada".into()),
            case_insensitive: false,
        }],
        should: Vec::new(),
        must_not: Vec::new(),
        minimum_should_match: None,
    }
}

#[test]
fn a_streaming_index_answers_what_a_normal_one_does() {
    // The whole feature, in one assertion. If these ever disagree, streaming
    // mode is a trap rather than an optimisation.
    let normal = corpus(None);
    let stream = corpus(Some("owner"));

    let q = adas_invoices();
    let want = normal.ids(&normal.request(q.clone()));
    let got = stream.ids(&stream.request(q));

    assert_eq!(want, vec!["1", "3"], "ada's two invoices");
    assert_eq!(got, want, "streaming and indexed must agree");
}

#[test]
fn sorting_and_aggregating_agree_too() {
    let normal = corpus(None);
    let stream = corpus(Some("owner"));

    let build = |f: &Fixture| {
        let mut req = f.request(Query::Term {
            field: "owner".into(),
            value: Value::Str("ada".into()),
            case_insensitive: false,
        });
        req.sort = vec![SortKey {
            field: "size".into(),
            desc: true,
            expr: None,
            missing_last: false,
        }];
        let mut aggs = BTreeMap::new();
        aggs.insert(
            "bytes".to_string(),
            Aggregation::Stats {
                field: "size".into(),
            },
        );
        req.aggs = aggs;
        req
    };

    let a = normal.engine.search(&build(&normal), None).expect("normal");
    let b = stream.engine.search(&build(&stream), None).expect("stream");

    let order = |r: &wagon_core::SearchResponse| -> Vec<String> {
        r.hits.iter().map(|h| h.id.to_string()).collect()
    };
    assert_eq!(order(&a), vec!["4", "3", "1", "2"], "largest first");
    assert_eq!(order(&b), order(&a), "sort order must agree");
    assert_eq!(
        b.aggs["bytes"]["sum"], a.aggs["bytes"]["sum"],
        "aggregations must agree: {:?} vs {:?}",
        b.aggs["bytes"], a.aggs["bytes"]
    );
    assert_eq!(a.aggs["bytes"]["sum"], 1260.0, "120 + 40 + 200 + 900");
}

#[test]
fn one_slice_never_sees_another() {
    let f = corpus(Some("owner"));
    let got = f.ids(&f.request(Query::Term {
        field: "owner".into(),
        value: Value::Str("bob".into()),
        case_insensitive: false,
    }));
    assert_eq!(got, vec!["5", "6"], "bob's mailbox, and only bob's");
}

#[test]
fn a_query_with_no_slice_is_refused_rather_than_scanning_everything() {
    // Answering this would mean reading every document in the index, which
    // is the cost streaming mode exists to avoid. Refusing says so.
    let f = corpus(Some("owner"));
    let err = f
        .engine
        .search(
            &f.request(Query::Match {
                field: "subject".into(),
                text: "invoice".into(),
                operator: None,
                fuzziness: None,
                boost: None,
                minimum_should_match: None,
                options: Default::default(),
            }),
            None,
        )
        .expect_err("a refusal");
    let message = err.to_string();
    assert!(
        message.contains("owner") && message.contains("streaming"),
        "the message should name the field and the mode: {message}"
    );
}

#[test]
fn a_slice_under_should_does_not_count() {
    // `owner = ada OR subject matches invoice` can match documents from any
    // mailbox, so the `should` clause is not a slice and taking it for one
    // would read the wrong documents and answer confidently from them.
    let f = corpus(Some("owner"));
    let err = f
        .engine
        .search(
            &f.request(Query::Bool {
                should: vec![
                    Query::Term {
                        field: "owner".into(),
                        value: Value::Str("ada".into()),
                        case_insensitive: false,
                    },
                    Query::Match {
                        field: "subject".into(),
                        text: "invoice".into(),
                        operator: None,
                        fuzziness: None,
                        boost: None,
                        minimum_should_match: None,
                        options: Default::default(),
                    },
                ],
                must: Vec::new(),
                filter: Vec::new(),
                must_not: Vec::new(),
                minimum_should_match: None,
            }),
            None,
        )
        .expect_err("a `should` is not a slice");
    assert!(err.to_string().contains("streaming"));
}

#[test]
fn the_schema_says_what_was_actually_built() {
    // A schema claiming a field is indexed when no postings exist for it
    // would make every later explanation wrong.
    let f = corpus(Some("owner"));
    let schema = f.engine.schema_of("mail").expect("schema");
    let by = |name: &str| schema.fields.iter().find(|x| x.name == name).unwrap();
    assert!(by("owner").indexed, "the slice key keeps its posting list");
    assert!(by("id").indexed, "the id is still looked up by");
    assert!(!by("subject").indexed, "the text is not inverted");
    assert!(!by("size").indexed, "nor is anything else");
    assert!(by("subject").stored, "but it is still stored");
    assert!(by("size").fast, "and fast fields are untouched");
}

#[test]
fn a_streaming_key_that_cannot_work_is_refused_at_create() {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = TantivyEngine::open(EngineOptions {
        data_dir: dir.path().to_path_buf(),
        snapshot_interval: None,
        ..Default::default()
    })
    .expect("open engine");
    let schema = |streaming: &str| IndexSchema {
        name: "t".into(),
        id_field: "id".into(),
        fields: vec![keyword("id"), keyword("owner"), text("subject")],
        counters: Vec::new(),
        analyzers: Vec::new(),
        streaming: Some(streaming.to_string()),
        commit_interval_ms: 10,
        shards: 1,
        routing_field: None,
        shard_nodes: None,
        placement_version: 0,
    };

    let err = engine
        .create_index(schema("nope"))
        .expect_err("unknown field");
    assert!(err.to_string().contains("nope"), "{err}");

    let err = engine
        .create_index(schema("subject"))
        .expect_err("text is not a slice key");
    assert!(err.to_string().contains("keyword"), "{err}");

    let err = engine
        .create_index(schema("id"))
        .expect_err("id is a lookup");
    assert!(err.to_string().contains("id field"), "{err}");
}
