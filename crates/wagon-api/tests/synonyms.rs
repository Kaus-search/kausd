//! Synonyms through the real engine, not just the query compiler.
//!
//! There is a unit suite for the expansion itself in `wagon-query`. This one
//! exists because that suite passed while the running server returned
//! "analyzer `gear` is not registered" for every query: the tests opened an
//! index with no tokenizers supplied, so it built its own registry, and the
//! engine supplied its own process-wide set, so the index's analyzers were
//! silently left out. The seam between those two is what is tested here.

use std::collections::BTreeMap;
use wagon_api::engine::Engine;
use wagon_api::{EngineOptions, TantivyEngine};
use wagon_core::doc::Document;
use wagon_core::schema::{AnalyzerDef, FieldDef, FieldType, IndexSchema};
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

fn text(name: &str, analyzer: &str) -> FieldDef {
    FieldDef {
        name: name.into(),
        ftype: FieldType::Text {
            analyzer: analyzer.into(),
            search_as_you_type: false,
            positions: true,
        },
        stored: true,
        indexed: true,
        fast: false,
        multi: false,
    }
}

struct Fixture {
    engine: TantivyEngine,
    _dir: tempfile::TempDir,
}

fn open(analyzers: Vec<AnalyzerDef>, analyzer: &str) -> Fixture {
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
            analyzers,
            name: "t".into(),
            id_field: "id".into(),
            fields: vec![keyword("id"), text("title", analyzer)],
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

impl Fixture {
    fn write(&self, id: &str, title: &str) {
        let mut fields = BTreeMap::new();
        fields.insert("id".to_string(), Value::Str(id.to_string()));
        fields.insert("title".to_string(), Value::Str(title.to_string()));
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

    fn hits(&self, query: Query) -> Vec<String> {
        let req = SearchRequest {
            rerank: None,
            index: "t".into(),
            query,
            from: 0,
            size: 20,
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
        };
        let mut ids: Vec<String> = self
            .engine
            .search(&req, None)
            .unwrap_or_else(|e| panic!("search: {e}"))
            .hits
            .into_iter()
            .map(|h| h.id)
            .collect();
        ids.sort();
        ids
    }

    fn matching(&self, text: &str) -> Vec<String> {
        self.hits(Query::Match {
            field: "title".into(),
            text: text.into(),
            operator: None,
            fuzziness: None,
            boost: None,
            minimum_should_match: None,
            options: Default::default(),
        })
    }
}

fn gear() -> Vec<AnalyzerDef> {
    vec![AnalyzerDef {
        stopwords: Vec::new(),
        name: "gear".into(),
        base: "english".into(),
        synonyms: vec![vec![
            "laptop".to_string(),
            "notebook".to_string(),
            "ultrabook".to_string(),
        ]],
    }]
}

#[test]
fn an_index_analyzer_reaches_queries_through_the_engine() {
    let f = open(gear(), "gear");
    f.write("1", "a thin laptop");
    f.write("2", "cheap notebooks for students");
    f.write("3", "a fast ultrabook");
    f.write("4", "a desktop computer");

    // Each of the three words finds all three documents. Before the engine
    // was taught to let an index build its own registry, every one of these
    // was an error rather than a result.
    for word in ["laptop", "notebooks", "ultrabook"] {
        assert_eq!(
            f.matching(word),
            ["1", "2", "3"],
            "searching for {word} through the engine"
        );
    }
    assert_eq!(f.matching("desktop"), ["4"]);
}

#[test]
fn an_index_with_no_analyzers_of_its_own_still_works() {
    // The fast path, which uses the engine's shared set. Most indices are
    // this one, and it must not have been disturbed.
    let f = open(Vec::new(), "english");
    f.write("1", "a thin laptop");
    f.write("2", "a cheap notebook");
    assert_eq!(f.matching("laptop"), ["1"]);
    assert_eq!(f.matching("notebooks"), ["2"], "stemming still applies");
}

#[test]
fn a_phrase_does_not_expand_through_the_engine_either() {
    let f = open(gear(), "gear");
    f.write("1", "a thin laptop case");
    f.write("2", "a notebook case");
    assert_eq!(
        f.hits(Query::Phrase {
            field: "title".into(),
            text: "notebook case".into(),
            slop: 0,
            boost: None,
            options: Default::default(),
        }),
        ["2"],
        "a quoted phrase means its words"
    );
    assert_eq!(
        f.matching("notebook"),
        ["1", "2"],
        "the same word unquoted still expands"
    );
}
