//! Growing an index's schema without losing what it holds.
//!
//! These run against the real Tantivy-backed engine rather than the in-memory
//! reference, because the thing under test is exactly what the reference does
//! not have: an inverted index that was built without the new field and has to
//! be rebuilt to know about it.

use std::collections::BTreeMap;
use wagon_api::engine::Engine;
use wagon_api::{EngineOptions, TantivyEngine};
use wagon_core::doc::Document;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema};
use wagon_core::{DocId, Query, SearchRequest, Value, WriteOp};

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

impl Fixture {
    fn new() -> Fixture {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine = TantivyEngine::open(EngineOptions {
            data_dir: dir.path().to_path_buf(),
            snapshot_interval: None,
            ..Default::default()
        })
        .expect("open engine");
        engine
            .create_index(IndexSchema {
                streaming: None,
                analyzers: Vec::new(),
                name: "t".into(),
                id_field: "id".into(),
                fields: vec![keyword("id"), text("title")],
                counters: Vec::new(),
                commit_interval_ms: 10,
                shards: 1,
                routing_field: None,
                shard_nodes: None,
                placement_version: 0,
            })
            .expect("create index");
        Fixture { engine, _dir: dir }
    }

    fn write(&self, id: &str, pairs: &[(&str, Value)]) {
        let mut fields = BTreeMap::new();
        fields.insert("id".to_string(), Value::Str(id.to_string()));
        for (k, v) in pairs {
            fields.insert((*k).to_string(), v.clone());
        }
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

    fn ids(&self, query: Query) -> Vec<String> {
        self.engine.refresh("t").expect("refresh");
        // Built from JSON so the test says only what it cares about and the
        // rest comes from the request's own defaults.
        let mut req: SearchRequest = serde_json::from_value(serde_json::json!({
            "index": "t",
            "size": 50
        }))
        .expect("request");
        req.query = query;
        let res = self.engine.search(&req, None).expect("search");
        let mut ids: Vec<String> = res.hits.into_iter().map(|h| h.id.to_string()).collect();
        ids.sort();
        ids
    }
}

fn term(field: &str, v: &str) -> Query {
    Query::Term {
        field: field.into(),
        value: Value::Str(v.into()),
        case_insensitive: false,
    }
}

/// The whole point: documents survive, and the new field becomes searchable on
/// the values those documents were already carrying.
#[test]
fn an_added_field_becomes_searchable_on_documents_already_written() {
    let f = Fixture::new();
    f.write("1", &[("title", Value::Str("alpha".into()))]);
    f.write("2", &[("title", Value::Str("beta".into()))]);
    assert_eq!(f.ids(term("title", "alpha")), vec!["1"]);

    f.engine
        .add_fields("t", vec![keyword("tag")])
        .expect("add tag");

    // Nothing was lost.
    assert_eq!(f.ids(term("title", "alpha")), vec!["1"]);
    assert_eq!(f.ids(term("title", "beta")), vec!["2"]);
    assert_eq!(f.ids(Query::MatchAll).len(), 2);

    // And the new field works for writes that follow.
    f.write(
        "3",
        &[
            ("title", Value::Str("gamma".into())),
            ("tag", Value::Str("x".into())),
        ],
    );
    assert_eq!(f.ids(term("tag", "x")), vec!["3"]);
}

/// Wagon will not take a field it was not told about, which is why a mapping has
/// to grow *before* the document that needs it is written and not after.
///
/// This is the engine's half of dynamic mapping: a translation layer that wants
/// Elasticsearch's behaviour has to look at the document, add what is missing,
/// and only then write. There is no second chance, because an undeclared value
/// is not stored anywhere for a later rebuild to find.
#[test]
fn an_undeclared_field_is_refused_rather_than_carried_along() {
    let f = Fixture::new();
    let mut fields = BTreeMap::new();
    fields.insert("id".to_string(), Value::Str("1".into()));
    fields.insert("title".to_string(), Value::Str("alpha".into()));
    fields.insert("tag".to_string(), Value::Str("carried".into()));
    let err = f
        .engine
        .apply(
            "t",
            WriteOp::Index {
                doc: Document {
                    id: DocId::from("1".to_string()),
                    fields,
                },
                if_version: None,
            },
        )
        .expect_err("undeclared fields are refused")
        .to_string();
    assert!(err.contains("tag"), "the field should be named: {err}");

    // Declare it, and the same write goes through and is searchable.
    f.engine.add_fields("t", vec![keyword("tag")]).expect("add");
    f.write(
        "1",
        &[
            ("title", Value::Str("alpha".into())),
            ("tag", Value::Str("carried".into())),
        ],
    );
    assert_eq!(f.ids(term("tag", "carried")), vec!["1"]);
}

#[test]
fn several_fields_of_different_types_can_be_added_at_once() {
    let f = Fixture::new();
    f.write("1", &[("title", Value::Str("alpha".into()))]);
    f.engine
        .add_fields("t", vec![keyword("tag"), number("n")])
        .expect("add both");
    f.write(
        "1",
        &[
            ("title", Value::Str("alpha".into())),
            ("tag", Value::Str("x".into())),
            ("n", Value::I64(7)),
        ],
    );
    assert_eq!(f.ids(term("tag", "x")), vec!["1"]);
    assert_eq!(
        f.ids(Query::Term {
            field: "n".into(),
            value: Value::I64(7),
            case_insensitive: false,
        }),
        vec!["1"]
    );
}

/// Asking for a field that is already there, exactly as it is, is not an error:
/// a caller may ask without checking first.
#[test]
fn adding_a_field_that_already_matches_does_nothing() {
    let f = Fixture::new();
    f.write("1", &[("title", Value::Str("alpha".into()))]);
    f.engine
        .add_fields("t", vec![text("title")])
        .expect("no-op");
    assert_eq!(f.ids(term("title", "alpha")), vec!["1"]);
}

/// Redefining a field is refused, because the documents already written mean
/// the old thing and re-reading them under a new type would be a guess.
#[test]
fn redefining_an_existing_field_is_refused_by_name() {
    let f = Fixture::new();
    f.write("1", &[("title", Value::Str("alpha".into()))]);
    let err = f
        .engine
        .add_fields("t", vec![number("title")])
        .expect_err("should refuse")
        .to_string();
    assert!(err.contains("title"), "{err}");
    assert!(err.contains("already exists"), "{err}");
    // And the index still works.
    assert_eq!(f.ids(term("title", "alpha")), vec!["1"]);
}

#[test]
fn adding_to_an_index_that_does_not_exist_says_so() {
    let f = Fixture::new();
    let err = f
        .engine
        .add_fields("nope", vec![keyword("x")])
        .expect_err("should refuse")
        .to_string();
    assert!(err.contains("nope"), "{err}");
}

/// A rebuild leaves no staging directory behind, and the index directory is
/// still the one the engine reads from.
#[test]
fn a_rebuild_leaves_no_leftover_directories() {
    let f = Fixture::new();
    f.write("1", &[("title", Value::Str("alpha".into()))]);
    f.engine.add_fields("t", vec![keyword("tag")]).expect("add");

    let indices = f._dir.path().join("indices");
    let names: Vec<String> = std::fs::read_dir(&indices)
        .expect("read indices")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        vec!["t".to_string()],
        "only the index itself: {names:?}"
    );
}

/// The schema on disk is what boot reads, so the added field has to survive a
/// restart -- along with every document.
#[test]
fn the_added_field_survives_a_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let opts = || EngineOptions {
        data_dir: dir.path().to_path_buf(),
        snapshot_interval: None,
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
                fields: vec![keyword("id"), text("title")],
                counters: Vec::new(),
                commit_interval_ms: 10,
                shards: 1,
                routing_field: None,
                shard_nodes: None,
                placement_version: 0,
            })
            .expect("create");
        engine.add_fields("t", vec![keyword("tag")]).expect("add");
        let mut fields = BTreeMap::new();
        fields.insert("id".to_string(), Value::Str("1".into()));
        fields.insert("title".to_string(), Value::Str("alpha".into()));
        fields.insert("tag".to_string(), Value::Str("carried".into()));
        engine
            .apply(
                "t",
                WriteOp::Index {
                    doc: Document {
                        id: DocId::from("1".to_string()),
                        fields,
                    },
                    if_version: None,
                },
            )
            .expect("write");
        engine.refresh("t").expect("refresh");
    }

    let engine = TantivyEngine::open(opts()).expect("reopen");
    let info = engine.index_info("t").expect("info");
    assert!(
        info.schema.fields.iter().any(|f| f.name == "tag"),
        "the added field should be in the schema after a restart"
    );
    assert_eq!(
        engine.count("t", &term("tag", "carried")).expect("count"),
        1,
        "and the document should still be findable by it"
    );
}
