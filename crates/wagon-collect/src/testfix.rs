//! Small real indexes to collect over.
//!
//! The collectors are about segments, fast-field columns and merges, so the tests
//! build actual Tantivy indexes through `wagon-index` rather than mocking the reader.
//! `commit()` between batches is how a test gets more than one segment, which is
//! where the collapse merge has to be right.

use std::sync::Arc;
use tantivy::query::{AllQuery, BooleanQuery, ConstScoreQuery, Occur, Query, TermQuery};
use tantivy::schema::IndexRecordOption;
use tantivy::Term;
use tempfile::TempDir;
use wagon_core::schema::{FieldDef, FieldType};
use wagon_core::{Document, IndexSchema, Value};
use wagon_index::{IndexOptions, IndexReader, WagonIndex};

pub fn field(name: &str, ftype: FieldType, fast: bool, multi: bool) -> FieldDef {
    FieldDef {
        name: name.into(),
        ftype,
        stored: true,
        indexed: true,
        fast,
        multi,
    }
}

pub fn keyword(name: &str, fast: bool, multi: bool) -> FieldDef {
    field(name, FieldType::Keyword { lowercase: false }, fast, multi)
}

/// The schema every test in this crate uses.
pub fn test_schema() -> IndexSchema {
    IndexSchema {
        streaming: None,
        analyzers: Vec::new(),
        name: "t".into(),
        id_field: "id".into(),
        fields: vec![
            keyword("id", true, false),
            keyword("group", true, false),
            keyword("tags", true, true),
            field("n", FieldType::I64, true, false),
            field("many", FieldType::I64, true, true),
            field("price", FieldType::F64, true, false),
            field("flag", FieldType::Bool, true, false),
            field("ts", FieldType::Date, true, false),
            // Present on only some documents, so `missing` has something to mean.
            field("opt", FieldType::I64, true, false),
            // Declared but not fast: sorting or aggregating on it must be refused.
            field("slow", FieldType::I64, false, false),
        ],
        counters: vec![],
        commit_interval_ms: 1_000,
        shards: 1,
        routing_field: None,
        shard_nodes: None,
        placement_version: 0,
    }
}

pub struct Fixture {
    _dir: TempDir,
    pub index: WagonIndex,
}

impl Fixture {
    pub fn new(schema: IndexSchema) -> Fixture {
        let dir = TempDir::new().expect("tempdir");
        let index = WagonIndex::open_with(
            dir.path(),
            schema,
            IndexOptions {
                search_threads: 1,
                writer_heap_bytes: 15_000_000,
                writer_threads: 1,
                tokenizers: None,
                // Tests drive commits by hand: a background committer would make
                // the segment layout, and so the collapse merge, non-deterministic.
                background_commit: false,
                // And for the same reason: a graph that appears part-way
                // through a test would change which path `knn` took between
                // one assertion and the next.
                background_vector_graphs: false,
                ..IndexOptions::default()
            },
        )
        .expect("open index");
        Fixture { _dir: dir, index }
    }

    pub fn default() -> Fixture {
        Fixture::new(test_schema())
    }

    pub fn add(&self, doc: Document) -> &Self {
        self.index.index_doc(&doc).expect("index doc");
        self
    }

    /// Index a batch and seal it into its own segment.
    pub fn segment(&self, docs: Vec<Document>) -> &Self {
        for doc in docs {
            self.add(doc);
        }
        self.index.commit().expect("commit");
        self
    }

    pub fn reader(&self) -> IndexReader {
        self.index.reader()
    }
}

/// `id` plus whatever the caller passes.
pub fn doc(id: &str, fields: Vec<(&str, Value)>) -> Document {
    let mut d = Document::new(id);
    for (k, v) in fields {
        d.fields.insert(k.to_string(), v);
    }
    d
}

/// A document with just an id and `n`.
pub fn numbered(id: &str, n: i64) -> Document {
    doc(id, vec![("n", Value::I64(n))])
}

pub fn all() -> Box<dyn Query> {
    Box::new(AllQuery)
}

/// A query that scores each named group with a constant, so a score sort has
/// something predictable to order.
pub fn scored_by_group(reader: &IndexReader, groups: &[(&str, f32)]) -> Box<dyn Query> {
    let field = reader.fields().field("group").expect("group field");
    let clauses: Vec<(Occur, Box<dyn Query>)> = groups
        .iter()
        .map(|(group, score)| {
            let term = TermQuery::new(
                Term::from_field_text(field, group),
                IndexRecordOption::Basic,
            );
            (
                Occur::Should,
                Box::new(ConstScoreQuery::new(Box::new(term), *score)) as Box<dyn Query>,
            )
        })
        .collect();
    Box::new(BooleanQuery::new(clauses))
}

/// A keyword term query, for filter aggregations that need a real Tantivy query.
pub fn term_query(reader: &IndexReader, field_name: &str, value: &str) -> Arc<dyn Query> {
    let field = reader.fields().field(field_name).expect("field");
    Arc::new(TermQuery::new(
        Term::from_field_text(field, value),
        IndexRecordOption::Basic,
    ))
}
